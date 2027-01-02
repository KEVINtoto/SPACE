use std::{
    collections::HashMap,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use pplx_space_spaced_guest_ui_model::{MAX_CLIPBOARD_BYTES, ToolError, ToolErrorCode};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask,
            PropMode, Property, PropertyNotifyEvent, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
            SelectionRequestEvent, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use super::Desktop;
use super::{error, guest_error};
use crate::computer::capture::Operation;

const CHUNK: usize = 64 * 1024;
const SELECTION_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TRANSFERS: usize = 8;

pub(super) struct Clipboard {
    window: Window,
    text: Option<Arc<String>>,
    outgoing: HashMap<(Window, Atom), Transfer>,
}

struct Transfer {
    data: Arc<String>,
    target: Atom,
    offset: usize,
    expires: Instant,
}

impl Clipboard {
    pub(super) fn new(conn: &RustConnection, root: Window) -> Result<Self, ToolError> {
        let window = conn.generate_id().map_err(guest_error)?;
        conn.create_window(
            0,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(guest_error)?
        .check()
        .map_err(guest_error)?;
        Ok(Self {
            window,
            text: None,
            outgoing: HashMap::new(),
        })
    }
}

impl Desktop {
    pub(super) fn owns_clipboard(&self) -> Result<bool, ToolError> {
        self.clipboard_owner()
            .map(|owner| owner == self.clipboard.window)
    }

    fn clipboard_owner(&self) -> Result<Window, ToolError> {
        Ok(self
            .conn
            .get_selection_owner(self.atoms.CLIPBOARD)
            .map_err(guest_error)?
            .reply()
            .map_err(guest_error)?
            .owner)
    }

    pub(super) fn clipboard_write(&mut self, text: Option<String>) -> Result<(), ToolError> {
        let owner = if text.is_some() {
            self.clipboard.window
        } else {
            x11rb::NONE
        };
        self.conn
            .set_selection_owner(owner, self.atoms.CLIPBOARD, x11rb::CURRENT_TIME)
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)?;
        if self.clipboard_owner()? != owner {
            return Err(guest_error("could not claim X11 clipboard"));
        }
        self.clipboard.text = text.map(Arc::new);
        Ok(())
    }

    pub(super) fn clipboard_read(
        &mut self,
        run: &Operation<'_>,
    ) -> Result<Option<String>, ToolError> {
        let owner = self.clipboard_owner()?;
        if owner == x11rb::NONE {
            return Ok(None);
        }
        if owner == self.clipboard.window {
            return Ok(self.clipboard.text.as_deref().cloned());
        }
        for target in [self.atoms.UTF8_STRING, AtomEnum::STRING.into()] {
            if let Some(bytes) = self.read_target(target, run)? {
                let text = if target == u32::from(AtomEnum::STRING) {
                    bytes.into_iter().map(char::from).collect()
                } else {
                    String::from_utf8(bytes).map_err(guest_error)?
                };
                if text.len() > MAX_CLIPBOARD_BYTES {
                    return Err(clipboard_too_large());
                }
                return Ok(Some(text));
            }
        }
        Err(error(
            ToolErrorCode::GuestError,
            "X11 clipboard owner does not provide text",
        ))
    }

    fn read_target(
        &mut self,
        target: Atom,
        run: &Operation<'_>,
    ) -> Result<Option<Vec<u8>>, ToolError> {
        let window = self.clipboard.window;
        let property = self.atoms.AGENT_COMPUTER_CLIPBOARD;
        let end = Instant::now() + SELECTION_TIMEOUT;
        self.pump_events()?;
        self.conn
            .delete_property(window, property)
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)?;
        self.conn
            .convert_selection(
                window,
                self.atoms.CLIPBOARD,
                target,
                property,
                x11rb::CURRENT_TIME,
            )
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)?;
        loop {
            let event = self.next_event(run, end)?;
            if let Event::SelectionNotify(notify) = event
                && notify.requestor == window
                && notify.selection == self.atoms.CLIPBOARD
                && notify.target == target
            {
                if notify.property == x11rb::NONE {
                    return Ok(None);
                }
                if notify.property == property {
                    break;
                }
            }
            self.service_event(event)?;
        }
        let read = |desktop: &Desktop| {
            desktop
                .conn
                .get_property(
                    true,
                    window,
                    property,
                    AtomEnum::ANY,
                    0,
                    (MAX_CLIPBOARD_BYTES / 4) as u32,
                )
                .map_err(guest_error)?
                .reply()
                .map_err(guest_error)
        };
        let data = read(self)?;
        if data.bytes_after != 0 {
            return Err(clipboard_too_large());
        }
        if data.type_ != self.atoms.INCR {
            if data.type_ != target || data.format != 8 {
                return Err(guest_error("invalid X11 clipboard reply"));
            }
            return Ok(Some(data.value));
        }
        if data
            .value32()
            .and_then(|mut sizes| sizes.next())
            .is_some_and(|size| size as usize > MAX_CLIPBOARD_BYTES)
        {
            return Err(clipboard_too_large());
        }
        let mut bytes = Vec::new();
        loop {
            let event = self.next_event(run, end)?;
            if let Event::PropertyNotify(notify) = event
                && notify.window == window
                && notify.atom == property
                && notify.state == Property::NEW_VALUE
            {
                let chunk = read(self)?;
                if chunk.type_ == x11rb::NONE {
                    continue;
                }
                if chunk.type_ != target || chunk.format != 8 {
                    return Err(guest_error("invalid X11 clipboard chunk"));
                }
                if chunk.bytes_after != 0 || chunk.value.len() > MAX_CLIPBOARD_BYTES - bytes.len() {
                    return Err(clipboard_too_large());
                }
                if chunk.value.is_empty() {
                    return Ok(Some(bytes));
                }
                bytes.extend(chunk.value);
            } else {
                self.service_event(event)?;
            }
        }
    }

    fn next_event(&self, run: &Operation<'_>, end: Instant) -> Result<Event, ToolError> {
        loop {
            run.check()?;
            if Instant::now() >= end {
                return Err(error(
                    ToolErrorCode::GuestError,
                    "X11 clipboard owner did not respond",
                ));
            }
            if let Some(event) = self.conn.poll_for_event().map_err(guest_error)? {
                return Ok(event);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub(crate) fn pump_events(&mut self) -> Result<(), ToolError> {
        self.clipboard
            .outgoing
            .retain(|_, transfer| transfer.expires > Instant::now());
        for _ in 0..64 {
            let Some(event) = self.conn.poll_for_event().map_err(guest_error)? else {
                break;
            };
            self.service_event(event)?;
        }
        Ok(())
    }

    fn service_event(&mut self, event: Event) -> Result<(), ToolError> {
        match event {
            Event::SelectionRequest(request) if request.selection == self.atoms.CLIPBOARD => {
                // The requestor can destroy its window before we reply.
                let _ = self.selection_request(request);
            }
            Event::SelectionClear(clear) if clear.selection == self.atoms.CLIPBOARD => {
                if !self.owns_clipboard()? {
                    self.clipboard.text = None;
                }
            }
            Event::PropertyNotify(notify) if notify.state == Property::DELETE => {
                let _ = self.send_chunk(notify);
            }
            _ => (),
        }
        Ok(())
    }

    fn selection_request(&mut self, request: SelectionRequestEvent) -> Result<(), ToolError> {
        let mut property = request.property;
        if property == x11rb::NONE {
            property = request.target;
        }
        let accepted = self.serve_target(request, property).unwrap_or(false);
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if accepted { property } else { x11rb::NONE },
        };
        self.conn
            .send_event(false, request.requestor, EventMask::NO_EVENT, notify)
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)
    }

    fn serve_target(
        &mut self,
        request: SelectionRequestEvent,
        property: Atom,
    ) -> Result<bool, ToolError> {
        let Some(text) = self.clipboard.text.clone() else {
            return Ok(false);
        };
        if request.target == self.atoms.TARGETS {
            let mut targets = vec![self.atoms.TARGETS, self.atoms.UTF8_STRING, self.atoms.TEXT];
            if text.is_ascii() {
                targets.push(AtomEnum::STRING.into());
            }
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    &targets,
                )
                .map_err(guest_error)?
                .check()
                .map_err(guest_error)?;
            return Ok(true);
        }
        let target =
            if request.target == self.atoms.TEXT || request.target == self.atoms.UTF8_STRING {
                self.atoms.UTF8_STRING
            } else if request.target == u32::from(AtomEnum::STRING) && text.is_ascii() {
                AtomEnum::STRING.into()
            } else {
                return Ok(false);
            };
        if text.len() <= CHUNK {
            self.conn
                .change_property8(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    target,
                    text.as_bytes(),
                )
                .map_err(guest_error)?
                .check()
                .map_err(guest_error)?;
        } else {
            let key = (request.requestor, property);
            if self.clipboard.outgoing.len() == MAX_TRANSFERS
                || self.clipboard.outgoing.contains_key(&key)
            {
                return Ok(false);
            }
            self.conn
                .change_window_attributes(
                    request.requestor,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )
                .map_err(guest_error)?
                .check()
                .map_err(guest_error)?;
            self.conn
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    self.atoms.INCR,
                    &[text.len() as u32],
                )
                .map_err(guest_error)?
                .check()
                .map_err(guest_error)?;
            self.clipboard.outgoing.insert(
                key,
                Transfer {
                    data: text,
                    target,
                    offset: 0,
                    expires: Instant::now() + SELECTION_TIMEOUT,
                },
            );
        }
        Ok(true)
    }

    fn send_chunk(&mut self, notify: PropertyNotifyEvent) -> Result<(), ToolError> {
        let key = (notify.window, notify.atom);
        let Some(mut transfer) = self.clipboard.outgoing.remove(&key) else {
            return Ok(());
        };
        let end = (transfer.offset + CHUNK).min(transfer.data.len());
        self.conn
            .change_property8(
                PropMode::REPLACE,
                notify.window,
                notify.atom,
                transfer.target,
                transfer
                    .data
                    .as_bytes()
                    .get(transfer.offset..end)
                    .ok_or_else(|| guest_error("clipboard transfer range is invalid"))?,
            )
            .map_err(guest_error)?
            .check()
            .map_err(guest_error)?;
        if transfer.offset != end {
            transfer.offset = end;
            self.clipboard.outgoing.insert(key, transfer);
        }
        Ok(())
    }
}

fn clipboard_too_large() -> ToolError {
    error(ToolErrorCode::QuotaExceeded, "X11 clipboard exceeds 1 MiB")
}
