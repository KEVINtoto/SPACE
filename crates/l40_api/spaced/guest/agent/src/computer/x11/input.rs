use std::time::Duration;

use pplx_space_spaced_guest_ui_model::{
    ComputerAction, ComputerTypeMode, MouseButton, Point, ToolError,
};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt, KEY_PRESS_EVENT,
            KEY_RELEASE_EVENT, KeyButMask, MOTION_NOTIFY_EVENT,
        },
        xtest::ConnectionExt as _,
    },
};
use xkeysym::{KeyCode, Keysym, key};

use super::Desktop;
use crate::computer::capture::Operation;
use crate::{guest_error, invalid};

const CLIPBOARD_RESTORE_GRACE_MS: u64 = 800;

#[derive(Default)]
pub(super) struct Held {
    keys: Vec<u8>,
    buttons: Vec<u8>,
}

impl Desktop {
    pub(super) fn event(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), ToolError> {
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)
    }

    fn move_mouse(&self, point: Point) -> Result<(), ToolError> {
        let x = i16::try_from(point.x).map_err(guest_error)?;
        let y = i16::try_from(point.y).map_err(guest_error)?;
        self.event(MOTION_NOTIFY_EVENT, 0, x, y)
    }

    fn button_down(&mut self, button: u8) -> Result<(), ToolError> {
        self.held.buttons.push(button);
        self.event(BUTTON_PRESS_EVENT, button, 0, 0)
    }

    fn button_up(&mut self, button: u8) -> Result<(), ToolError> {
        self.event(BUTTON_RELEASE_EVENT, button, 0, 0)?;
        self.held.buttons.retain(|held| *held != button);
        Ok(())
    }

    fn key_down(&mut self, code: u8) -> Result<(), ToolError> {
        if !self.held.keys.contains(&code) {
            self.held.keys.push(code);
            self.event(KEY_PRESS_EVENT, code, 0, 0)?;
        }
        Ok(())
    }

    fn key_up(&mut self, code: u8) -> Result<(), ToolError> {
        self.event(KEY_RELEASE_EVENT, code, 0, 0)?;
        self.held.keys.retain(|held| *held != code);
        Ok(())
    }

    pub(super) fn release_inherited_input(&mut self) -> Result<(), ToolError> {
        // XTest state belongs to the display and can survive a killed daemon.
        let keymap = self
            .conn
            .query_keymap()
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        for code in 8..=u8::MAX {
            if keymap
                .keys
                .get(usize::from(code / 8))
                .is_some_and(|byte| byte & (1 << (code % 8)) != 0)
            {
                self.event(KEY_RELEASE_EVENT, code, 0, 0)?;
            }
        }
        let pointer = self
            .conn
            .query_pointer(self.root)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        let buttons = [
            KeyButMask::BUTTON1,
            KeyButMask::BUTTON2,
            KeyButMask::BUTTON3,
            KeyButMask::BUTTON4,
            KeyButMask::BUTTON5,
        ];
        for (index, mask) in buttons.into_iter().enumerate() {
            if u16::from(pointer.mask) & u16::from(mask) != 0 {
                self.event(BUTTON_RELEASE_EVENT, (index + 1) as u8, 0, 0)?;
            }
        }
        Ok(())
    }

    pub(super) fn release_all_held_keys(&mut self) -> Result<(), ToolError> {
        let mut result = Ok(());
        for code in self.held.keys.clone().into_iter().rev() {
            result = self.key_up(code).and(result);
        }
        for button in self.held.buttons.clone().into_iter().rev() {
            result = self.button_up(button).and(result);
        }
        result
    }

    fn click(
        &mut self,
        point: Point,
        button: u8,
        count: u8,
        run: &mut Operation<'_>,
    ) -> Result<(), ToolError> {
        self.move_mouse(point)?;
        for i in 0..count {
            if i > 0 {
                run.wait(self, Duration::from_millis(60))?;
            }
            self.button_down(button)?;
            self.button_up(button)?;
        }
        Ok(())
    }

    fn drag(
        &mut self,
        from: Point,
        to: Point,
        button: u8,
        run: &mut Operation<'_>,
    ) -> Result<(), ToolError> {
        self.move_mouse(from)?;
        self.button_down(button)?;
        let steps = 20;
        for step in 1..=steps {
            run.wait(self, Duration::from_millis(20))?;
            self.move_mouse(Point {
                x: (from.x * (steps - step) + to.x * step) / steps,
                y: (from.y * (steps - step) + to.y * step) / steps,
            })?;
        }
        self.button_up(button)
    }

    fn scroll(
        &mut self,
        point: Point,
        dx: i32,
        dy: i32,
        run: &mut Operation<'_>,
    ) -> Result<(), ToolError> {
        self.move_mouse(point)?;
        for (delta, negative, positive) in [(dy, 4, 5), (dx, 6, 7)] {
            let button = if delta < 0 { negative } else { positive };
            for _ in 0..delta.unsigned_abs().div_ceil(120) {
                run.check()?;
                self.button_down(button)?;
                self.button_up(button)?;
            }
        }
        Ok(())
    }

    fn chord(
        &mut self,
        codes: &[u8],
        repeat: u32,
        hold_ms: u64,
        run: &mut Operation<'_>,
    ) -> Result<(), ToolError> {
        for index in 0..repeat {
            run.check()?;
            let mut transient = Vec::new();
            for &code in codes {
                if !self.held.keys.contains(&code) {
                    self.key_down(code)?;
                    transient.push(code);
                }
            }
            if hold_ms > 0 {
                run.wait(self, Duration::from_millis(hold_ms))?;
            }
            for code in transient.into_iter().rev() {
                self.key_up(code)?;
            }
            if index + 1 < repeat {
                run.wait(self, Duration::from_millis(20))?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply(
        &mut self,
        action: &ComputerAction,
        run: &mut Operation<'_>,
    ) -> Result<Option<String>, ToolError> {
        match action {
            ComputerAction::Observe => (),
            ComputerAction::Move { x, y } => self.move_mouse(Point { x: *x, y: *y })?,
            ComputerAction::Click { x, y, button }
            | ComputerAction::DoubleClick { x, y, button } => {
                let count = if matches!(action, ComputerAction::DoubleClick { .. }) {
                    2
                } else {
                    1
                };
                self.click(Point { x: *x, y: *y }, button_code(*button), count, run)?;
            }
            ComputerAction::Drag { from, to, button } => {
                self.drag(*from, *to, button_code(*button), run)?
            }
            ComputerAction::Scroll { x, y, dx, dy } => {
                self.scroll(Point { x: *x, y: *y }, *dx, *dy, run)?
            }
            ComputerAction::Key {
                key,
                repeat,
                hold_ms,
            }
            | ComputerAction::KeyCombo {
                key,
                repeat,
                hold_ms,
            } => {
                let codes = Keyboard::load(self)?.chord(key)?;
                self.chord(&codes, *repeat, *hold_ms, run)?;
            }
            ComputerAction::KeyDown { key } => {
                let code = Keyboard::load(self)?.unshifted(key)?;
                self.key_down(code)?;
            }
            ComputerAction::KeyUp { key } => {
                let code = Keyboard::load(self)?.unshifted(key)?;
                self.key_up(code)?;
            }
            ComputerAction::Type {
                text,
                mode,
                delay_ms,
                paste_shortcut,
                restore_clipboard,
            } => {
                self.type_text(
                    text,
                    *mode,
                    *delay_ms,
                    paste_shortcut.as_deref(),
                    *restore_clipboard,
                    run,
                )?;
            }
            ComputerAction::ClipboardRead => {
                let text = self.clipboard_read(run)?.unwrap_or_default();
                return Ok(Some(text));
            }
            ComputerAction::ClipboardWrite { text } => self.clipboard_write(Some(text.clone()))?,
            ComputerAction::Wait { duration_ms } => {
                run.wait(self, Duration::from_millis(*duration_ms))?
            }
        }
        Ok(None)
    }

    fn type_text(
        &mut self,
        text: &str,
        mode: ComputerTypeMode,
        delay_ms: u64,
        paste_shortcut: Option<&str>,
        restore: bool,
        run: &mut Operation<'_>,
    ) -> Result<(), ToolError> {
        let keyboard = Keyboard::load(self)?;
        if mode == ComputerTypeMode::Keystroke
            || (mode == ComputerTypeMode::Auto
                && text.len() <= 128
                && text.bytes().all(|b| b.is_ascii_graphic() || b == b' '))
        {
            let keys = text
                .chars()
                .map(|c| keyboard.codes(Keysym::from_char(c).raw()))
                .collect::<Result<Vec<_>, _>>();
            match keys {
                Ok(keys) => {
                    for codes in keys {
                        self.chord(&codes, 1, 0, run)?;
                        if delay_ms > 0 {
                            run.wait(self, Duration::from_millis(delay_ms))?;
                        }
                    }
                    return Ok(());
                }
                Err(error) if mode == ComputerTypeMode::Keystroke => return Err(error),
                Err(_) => (),
            }
        }
        let shortcut = keyboard.chord(paste_shortcut.unwrap_or("Ctrl+v"))?;
        let backup = if restore {
            self.clipboard_read(run)?
        } else {
            None
        };
        run.check()?;
        self.clipboard_write(Some(text.to_owned()))?;
        // Chromium checks the clipboard sequence across several reads before
        // inserting the text. Restoring the clipboard too soon aborts the paste.
        let minimum_delay = if restore {
            CLIPBOARD_RESTORE_GRACE_MS
        } else {
            150
        };
        let result = self
            .chord(&shortcut, 1, 0, run)
            .and_then(|()| run.wait(self, Duration::from_millis(delay_ms.max(minimum_delay))));
        if restore && self.owns_clipboard()? {
            self.clipboard_write(backup)?;
        }
        result
    }
}

fn button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
    }
}

pub(super) struct Keyboard {
    first: u8,
    columns: u8,
    symbols: Vec<u32>,
}

impl Keyboard {
    pub(super) fn load(desktop: &Desktop) -> Result<Self, ToolError> {
        let setup = desktop.conn.setup();
        let first = setup.min_keycode;
        let reply = desktop
            .conn
            .get_keyboard_mapping(first, setup.max_keycode - first + 1)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?;
        if reply.keysyms_per_keycode == 0 {
            return Err(guest_error("empty keyboard mapping"));
        }
        Ok(Self {
            first,
            columns: reply.keysyms_per_keycode,
            symbols: reply.keysyms,
        })
    }

    pub(super) fn lookup(&self, target: u32, column: u8) -> Option<u8> {
        (0..self.symbols.len() / usize::from(self.columns))
            .filter_map(|index| u8::try_from(usize::from(self.first) + index).ok())
            .find(|&code| {
                xkeysym::keysym(
                    KeyCode::from(code),
                    column,
                    KeyCode::from(self.first),
                    self.columns,
                    &self.symbols,
                )
                .is_some_and(|symbol| symbol.raw() == target)
            })
    }

    fn unshifted(&self, name: &str) -> Result<u8, ToolError> {
        self.lookup(named_symbol(name)?, 0)
            .ok_or_else(|| invalid("key is missing from the X11 keyboard layout"))
    }

    fn codes(&self, symbol: u32) -> Result<Vec<u8>, ToolError> {
        if let Some(code) = self.lookup(symbol, 0) {
            return Ok(vec![code]);
        }
        if let Some(code) = self.lookup(symbol, 1) {
            return Ok(vec![self.unshifted("Shift")?, code]);
        }
        Err(invalid("key is missing from the X11 keyboard layout"))
    }

    fn chord(&self, combo: &str) -> Result<Vec<u8>, ToolError> {
        if combo.len() > 128 {
            return Err(invalid("key chord is too long"));
        }
        if combo == "+" {
            return self.codes(key::plus);
        }
        let mut codes = Vec::new();
        let mut keys = combo.split('+').peekable();
        while let Some(name) = keys.next() {
            if keys.peek().is_some() {
                codes.push(self.unshifted(name)?);
            } else {
                let name = if codes.is_empty() {
                    name.to_owned()
                } else {
                    name.to_ascii_lowercase()
                };
                codes.extend(self.codes(named_symbol(&name)?)?);
            }
        }
        let mut unique = Vec::with_capacity(codes.len());
        for code in codes {
            if !unique.contains(&code) {
                unique.push(code);
            }
        }
        Ok(unique)
    }
}

fn named_symbol(name: &str) -> Result<u32, ToolError> {
    if let Some(character) = name.chars().next().filter(|c| c.len_utf8() == name.len()) {
        return Ok(Keysym::from_char(character).raw());
    }
    let name = name.to_ascii_lowercase();
    let symbol = match name.as_str() {
        "ctrl" | "control" | "mod" | "control_l" => key::Control_L,
        "control_r" => key::Control_R,
        "alt" | "alt_l" => key::Alt_L,
        "alt_r" => key::Alt_R,
        "shift" | "shift_l" => key::Shift_L,
        "shift_r" => key::Shift_R,
        "meta" | "super" | "win" | "super_l" => key::Super_L,
        "super_r" => key::Super_R,
        "enter" | "return" => key::Return,
        "esc" | "escape" => key::Escape,
        "backspace" => key::BackSpace,
        "delete" | "del" => key::Delete,
        "insert" => key::Insert,
        "space" => key::space,
        "tab" => key::Tab,
        "home" => key::Home,
        "end" => key::End,
        "pageup" | "page_up" | "prior" => key::Page_Up,
        "pagedown" | "page_down" | "next" => key::Page_Down,
        "left" | "arrowleft" => key::Left,
        "right" | "arrowright" => key::Right,
        "up" | "arrowup" => key::Up,
        "down" | "arrowdown" => key::Down,
        "capslock" | "caps_lock" => key::Caps_Lock,
        "numlock" | "num_lock" => key::Num_Lock,
        "printscreen" | "print" => key::Print,
        "pause" => key::Pause,
        "plus" => key::plus,
        _ => {
            let number = name
                .strip_prefix('f')
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| (1..=35).contains(n))
                .ok_or_else(|| invalid("unknown key name"))?;
            key::F1 + number - 1
        }
    };
    Ok(symbol)
}
