use pplx_space_spaced_guest_ui_model::{BrowserTypeMode, ToolError, ToolErrorCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;

use crate::error;

use super::{
    session::{Page, evaluate_in_world},
    transport::CdpError,
};

const MAX_SELECTOR: usize = 4 * 1024;
const MAX_TYPE_TEXT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub(crate) struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Interaction<'a> {
    Visible,
    Pointer,
    Edit,
    Select(&'a [String]),
}

pub(crate) async fn locate(
    page: &Page,
    selector: &str,
    interaction: Interaction<'_>,
    cancel: &CancellationToken,
) -> Result<Point, ToolError> {
    if selector.is_empty() || selector.len() > MAX_SELECTOR {
        return Err(error(
            ToolErrorCode::InvalidInput,
            "invalid browser selector length",
        ));
    }
    let world = page.locator_world(cancel).await?;
    let (interaction, values) = match interaction {
        Interaction::Visible => ("visible", None),
        Interaction::Pointer => ("actionable", None),
        Interaction::Edit => ("editable", None),
        Interaction::Select(values) => ("select", Some(values)),
    };
    let expression = format!(
        "({})({}, {}, {})",
        include_str!("locator.js"),
        json!(selector),
        json!(interaction),
        json!(values),
    );
    loop {
        let value = evaluate_in_world(page, &expression, true, Some(world), cancel).await?;
        if value.get("error").and_then(serde_json::Value::as_str) == Some("selector") {
            return Err(error(
                ToolErrorCode::InvalidInput,
                "invalid browser selector",
            ));
        }
        if value.get("error").and_then(serde_json::Value::as_str) == Some("selection") {
            return Err(error(
                ToolErrorCode::InvalidInput,
                "invalid values for the selected element",
            ));
        }
        let current: Option<Point> = serde_json::from_value(value)
            .map_err(|_| error(ToolErrorCode::GuestError, "invalid browser locator result"))?;
        if let Some(current) = current {
            return Ok(current);
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(CdpError::Cancelled.into()),
            _ = sleep(Duration::from_millis(35)) => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    name: String,
    code: String,
    virtual_key: u32,
    modifier: u32,
}

impl Key {
    pub fn parse(raw: &str) -> Result<Self, ToolError> {
        let named: Option<(&str, &str, u32, u32)> = match raw {
            "Ctrl" | "Control" | "Mod" | "ControlOrMeta" => Some(("Control", "ControlLeft", 17, 2)),
            "Meta" | "Cmd" | "Command" => Some(("Meta", "MetaLeft", 91, 4)),
            "Alt" | "Option" => Some(("Alt", "AltLeft", 18, 1)),
            "Shift" => Some(("Shift", "ShiftLeft", 16, 8)),
            "Enter" | "Return" => Some(("Enter", "Enter", 13, 0)),
            "Backspace" => Some(("Backspace", "Backspace", 8, 0)),
            "Delete" => Some(("Delete", "Delete", 46, 0)),
            "Esc" | "Escape" => Some(("Escape", "Escape", 27, 0)),
            "Tab" => Some(("Tab", "Tab", 9, 0)),
            "Space" | " " => Some((" ", "Space", 32, 0)),
            "ArrowLeft" | "Left" => Some(("ArrowLeft", "ArrowLeft", 37, 0)),
            "ArrowRight" | "Right" => Some(("ArrowRight", "ArrowRight", 39, 0)),
            "ArrowUp" | "Up" => Some(("ArrowUp", "ArrowUp", 38, 0)),
            "ArrowDown" | "Down" => Some(("ArrowDown", "ArrowDown", 40, 0)),
            "Home" => Some(("Home", "Home", 36, 0)),
            "End" => Some(("End", "End", 35, 0)),
            "PageUp" => Some(("PageUp", "PageUp", 33, 0)),
            "PageDown" => Some(("PageDown", "PageDown", 34, 0)),
            _ => None,
        };
        if let Some((name, code, virtual_key, modifier)) = named {
            return Ok(Self {
                name: name.into(),
                code: code.into(),
                virtual_key,
                modifier,
            });
        }
        if let Some(function) = raw.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
            && (1..=12).contains(&function)
        {
            return Ok(Self {
                name: raw.into(),
                code: raw.into(),
                virtual_key: 111 + function,
                modifier: 0,
            });
        }
        if let [key] = raw.as_bytes()
            && key.is_ascii_graphic()
        {
            let (code, virtual_key) = physical_key(*key);
            return Ok(Self {
                name: raw.into(),
                code,
                virtual_key,
                modifier: 0,
            });
        }
        Err(error(
            ToolErrorCode::InvalidInput,
            "unsupported browser key",
        ))
    }

    fn text(&self, modifiers: u32) -> Option<String> {
        if modifiers & 0b0111 != 0 {
            return None;
        }
        if self.name == "Enter" {
            return Some("\r".into());
        }
        let [character] = self.name.as_bytes() else {
            return None;
        };
        Some(if modifiers & 8 == 0 {
            self.name.clone()
        } else {
            let shifted = "ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()_+{}|:\"<>?~";
            let base = "abcdefghijklmnopqrstuvwxyz1234567890-=[]\\;',./`";
            base.bytes().position(|key| key == *character).map_or_else(
                || self.name.clone(),
                |index| {
                    (shifted.as_bytes().get(index).copied().unwrap_or(b'?') as char).to_string()
                },
            )
        })
    }
}

fn physical_key(key: u8) -> (String, u32) {
    if key.is_ascii_alphabetic() {
        return (
            format!("Key{}", key.to_ascii_uppercase() as char),
            u32::from(key.to_ascii_uppercase()),
        );
    }
    let (unshifted, shifted) = ("1234567890", "!@#$%^&*()");
    if let Some(index) = unshifted
        .bytes()
        .position(|value| value == key)
        .or_else(|| shifted.bytes().position(|value| value == key))
    {
        let digit = unshifted.as_bytes().get(index).copied().unwrap_or(b'0');
        return (format!("Digit{}", digit as char), u32::from(digit));
    }
    let (name, code) = match key {
        b';' | b':' => ("Semicolon", 186),
        b'=' | b'+' => ("Equal", 187),
        b',' | b'<' => ("Comma", 188),
        b'-' | b'_' => ("Minus", 189),
        b'.' | b'>' => ("Period", 190),
        b'/' | b'?' => ("Slash", 191),
        b'`' | b'~' => ("Backquote", 192),
        b'[' | b'{' => ("BracketLeft", 219),
        b'\\' | b'|' => ("Backslash", 220),
        b']' | b'}' => ("BracketRight", 221),
        b'\'' | b'"' => ("Quote", 222),
        _ => ("", u32::from(key)),
    };
    (name.into(), code)
}

#[derive(Default)]
pub(crate) struct HeldInputs {
    pub keys: Vec<(PageIdentity, Key)>,
    pub mouse: Option<(PageIdentity, Point)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PageIdentity {
    pub context: String,
    pub target: String,
}

impl HeldInputs {
    fn modifiers(&self, page: &Page) -> u32 {
        self.keys
            .iter()
            .filter(|(target, _)| page.identity == *target)
            .fold(0, |flags, (_, key)| flags | key.modifier)
    }

    pub async fn key_down(
        &mut self,
        page: &Page,
        key: Key,
        cancel: &CancellationToken,
    ) -> Result<bool, ToolError> {
        let was_held = self
            .keys
            .iter()
            .any(|(target, held)| *target == page.identity && held.code == key.code);
        if !was_held {
            self.keys.push((page.identity.clone(), key.clone()));
        }
        let modifiers = self.modifiers(page);
        let text = key.text(modifiers);
        let commands = if key.name.eq_ignore_ascii_case("a") && matches!(modifiers, 2 | 4) {
            &["selectAll"][..]
        } else {
            &[]
        };
        page.call(
            "Input.dispatchKeyEvent",
            json!({
                "type": if text.is_some() { "keyDown" } else { "rawKeyDown" },
                "modifiers": modifiers,
                "key": key.name,
                "code": key.code,
                "windowsVirtualKeyCode": key.virtual_key,
                "text": text.as_deref().unwrap_or_default(),
                "unmodifiedText": key.text(0).unwrap_or_default(),
                "autoRepeat": was_held,
                "commands": commands
            }),
            cancel,
        )
        .await?;
        Ok(!was_held)
    }

    pub async fn key_up(
        &mut self,
        page: &Page,
        key: &Key,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        self.keys
            .retain(|(target, held)| *target != page.identity || held.code != key.code);
        let result = page
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": self.modifiers(page),
                    "key": key.name,
                    "code": key.code,
                    "windowsVirtualKeyCode": key.virtual_key
                }),
                cancel,
            )
            .await;
        if result.is_err() {
            self.keys.push((page.identity.clone(), key.clone()));
        }
        result.map(|_| ())
    }

    pub async fn press(
        &mut self,
        page: &Page,
        combo: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        let normalized = if combo == "+" {
            vec!["+"]
        } else {
            combo.split('+').collect()
        };
        let keys = normalized
            .into_iter()
            .map(Key::parse)
            .collect::<Result<Vec<_>, _>>()?;
        if keys.len() > 5
            || keys
                .iter()
                .take(keys.len().saturating_sub(1))
                .any(|key| key.modifier == 0)
        {
            return Err(error(
                ToolErrorCode::InvalidInput,
                "invalid browser key combination",
            ));
        }
        let mut pressed = Vec::new();
        for key in keys {
            if self.key_down(page, key.clone(), cancel).await? {
                pressed.push(key);
            }
        }
        for key in pressed.iter().rev() {
            self.key_up(page, key, cancel).await?;
        }
        Ok(())
    }

    pub async fn click(
        &mut self,
        page: &Page,
        point: Point,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        page.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseMoved", "x": point.x, "y": point.y, "modifiers": self.modifiers(page)
            }),
            cancel,
        )
        .await?;
        self.mouse = Some((page.identity.clone(), point));
        page.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed", "x": point.x, "y": point.y, "button": "left",
                "buttons": 1, "clickCount": 1, "modifiers": self.modifiers(page)
            }),
            cancel,
        )
        .await?;
        self.release_mouse(page, point, cancel).await
    }

    pub async fn release_mouse(
        &mut self,
        page: &Page,
        point: Point,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        page.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased", "x": point.x, "y": point.y, "button": "left",
                "buttons": 0, "clickCount": 1, "modifiers": self.modifiers(page)
            }),
            cancel,
        )
        .await?;
        self.mouse = None;
        Ok(())
    }

    pub async fn scroll(
        &self,
        page: &Page,
        point: Point,
        dx: i32,
        dy: i32,
        cancel: &CancellationToken,
    ) -> Result<Value, ToolError> {
        page.call(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel", "x": point.x, "y": point.y, "deltaX": dx, "deltaY": dy,
                "modifiers": self.modifiers(page)
            }),
            cancel,
        )
        .await
    }

    pub async fn type_text(
        &mut self,
        page: &Page,
        text: &str,
        mode: BrowserTypeMode,
        delay_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<(), ToolError> {
        if text.len() > MAX_TYPE_TEXT {
            return Err(error(
                ToolErrorCode::QuotaExceeded,
                "browser text exceeds 1 MiB",
            ));
        }
        let ascii = text
            .bytes()
            .all(|byte| byte == b' ' || byte.is_ascii_graphic());
        if matches!(mode, BrowserTypeMode::InsertText) || !ascii {
            page.call("Input.insertText", json!({ "text": text }), cancel)
                .await?;
            return Ok(());
        }
        for character in text.chars() {
            self.press(page, character.encode_utf8(&mut [0; 4]), cancel)
                .await?;
            if delay_ms > 0 {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(CdpError::Cancelled.into()),
                    _ = sleep(Duration::from_millis(delay_ms)) => {}
                }
            }
        }
        Ok(())
    }
}
