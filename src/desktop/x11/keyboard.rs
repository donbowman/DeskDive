use super::*;

const SHIFT: u32 = 0xffe1;
pub(crate) const ESCAPE: u32 = 0xff1b;
pub(crate) const RETURN: u32 = 0xff0d;
pub(crate) const BACKSPACE: u32 = 0xff08;

pub(crate) fn symbol(key: &str) -> Option<u32> {
    let lower = key.to_ascii_lowercase();
    Some(match lower.as_str() {
        "ctrl" | "control" => 0xffe3,
        "shift" => SHIFT,
        "alt" => 0xffe9,
        "super" | "win" | "meta" | "cmd" => 0xffeb,
        "esc" | "escape" => ESCAPE,
        "enter" | "return" => RETURN,
        "backspace" => BACKSPACE,
        "delete" | "del" => 0xffff,
        "tab" => 0xff09,
        "space" => 0x20,
        "home" => 0xff50,
        "left" | "arrowleft" => 0xff51,
        "up" | "arrowup" => 0xff52,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        s if s.chars().count() == 1 => char_symbol(s.chars().next()?),
        s if s.starts_with('f') => {
            0xffbd
                + s[1..]
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=24).contains(n))?
        }
        _ => return None,
    })
}

pub(crate) fn char_symbol(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => RETURN,
        '\t' => 0xff09,
        '\u{8}' => BACKSPACE,
        '\u{20}'..='\u{7e}' | '\u{a0}'..='\u{ff}' => ch as u32,
        _ => 0x01000000 | ch as u32,
    }
}

struct Map {
    first: u8,
    reply: xproto::GetKeyboardMappingReply,
}

impl Map {
    fn read(conn: &RustConnection) -> XResult<Self> {
        let first = conn.setup().min_keycode;
        let count = conn.setup().max_keycode - first + 1;
        Ok(Self {
            first,
            reply: conn.get_keyboard_mapping(first, count)?.reply()?,
        })
    }

    fn entries(&self) -> impl DoubleEndedIterator<Item = (u8, &[u32])> {
        self.reply
            .keysyms
            .chunks_exact(usize::from(self.reply.keysyms_per_keycode))
            .enumerate()
            .map(|(i, row)| (self.first + i as u8, row))
    }

    fn lookup(&self, symbol: u32) -> Option<(u8, bool)> {
        self.entries().find_map(|(code, row)| {
            if row[0] == symbol {
                Some((code, false))
            } else if row.get(1) == Some(&symbol) {
                Some((code, true))
            } else {
                None
            }
        })
    }
}

pub(super) fn escape(conn: &RustConnection) -> XResult<u8> {
    Map::read(conn)?
        .lookup(ESCAPE)
        .map(|v| v.0)
        .ok_or_else(|| "XK_Escape".into())
}

fn send(conn: &RustConnection, code: u8, pressed: bool) -> XResult<()> {
    let event = if pressed {
        xproto::KEY_PRESS_EVENT
    } else {
        xproto::KEY_RELEASE_EVENT
    };
    conn.xtest_fake_input(event, code, 0, x11rb::NONE, 0, 0, 0)?
        .check()?;
    Ok(())
}

pub(super) fn key(conn: &RustConnection, key: &str, pressed: bool) -> Result<(), DesktopError> {
    let map = Map::read(conn).map_err(backend)?;
    let (code, _) = symbol(key)
        .and_then(|sym| map.lookup(sym))
        .ok_or_else(|| DesktopError::InvalidInput(format!("keysym {key}")))?;
    send(conn, code, pressed).map_err(backend)
}

fn tap(conn: &RustConnection, code: u8) -> XResult<()> {
    send(conn, code, true)?;
    send(conn, code, false)
}

// X11 sends a keycode, not the keysym. Clients may decode several queued
// KeyPress events together. Keep each distinct temporary symbol on a separate
// vacant keycode until the batch has been consumed.
struct TemporaryKeys<'a> {
    conn: &'a RustConnection,
    available: Vec<u8>,
    active: Vec<(u32, u8)>,
    width: u8,
}

impl TemporaryKeys<'_> {
    async fn bind(&mut self, sym: u32) -> XResult<u8> {
        if let Some((_, code)) = self.active.iter().find(|(s, _)| *s == sym) {
            return Ok(*code);
        }
        if self.active.len() == self.available.len() {
            self.finish_batch().await?;
        }
        let code = *self
            .available
            .get(self.active.len())
            .ok_or("X11 NoSymbol")?;
        let mut row = vec![0; usize::from(self.width)];
        row[0] = sym;
        self.conn
            .change_keyboard_mapping(1, code, self.width, &row)?
            .check()?;
        self.active.push((sym, code));
        Ok(code)
    }

    async fn finish_batch(&mut self) -> XResult<()> {
        if !self.active.is_empty() {
            // XTest acknowledges server delivery before the receiving client
            // handles MappingNotify. Allow two 60 Hz event-loop iterations,
            // once per batch. No blocking sleep on the Tokio worker.
            tokio::time::sleep(std::time::Duration::from_millis(34)).await;
            self.restore()?;
        }
        Ok(())
    }

    fn restore(&mut self) -> XResult<()> {
        if self.active.is_empty() {
            return Ok(());
        }
        let current = Map::read(self.conn)?;
        let blank = vec![0; usize::from(self.width)];
        let mut error = None;
        for (sym, code) in self.active.drain(..) {
            // Do not overwrite a concurrent keyboard layout change.
            if current.entries().any(|(c, row)| c == code && row[0] == sym)
                && let Err(e) = self
                    .conn
                    .change_keyboard_mapping(1, code, self.width, &blank)?
                    .check()
            {
                error = Some(e);
            }
        }
        if let Some(e) = error {
            return Err(e.into());
        }
        Ok(())
    }
}

impl Drop for TemporaryKeys<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

pub(super) async fn type_text(conn: &RustConnection, root: Window, text: &str) -> XResult<()> {
    let map = Map::read(conn)?;
    let mut temporary = TemporaryKeys {
        conn,
        available: map
            .entries()
            .rev()
            .filter(|(_, row)| row.iter().all(|&v| v == 0))
            .map(|(code, _)| code)
            .collect(),
        active: Vec::new(),
        width: map.reply.keysyms_per_keycode,
    };
    let caps = conn
        .query_pointer(root)?
        .reply()?
        .mask
        .contains(KeyButMask::LOCK);
    for ch in text.chars() {
        let sym = char_symbol(ch);
        let (code, shift) = match map.lookup(sym) {
            Some((code, shift)) => (code, shift ^ (ch.is_alphabetic() && caps)),
            None => (temporary.bind(sym).await?, false),
        };
        if shift {
            let (modifier, _) = map.lookup(SHIFT).ok_or("XK_Shift_L")?;
            send(conn, modifier, true)?;
            let result = tap(conn, code);
            send(conn, modifier, false)?;
            result?;
        } else {
            tap(conn, code)?;
        }
        tokio::task::yield_now().await;
    }
    temporary.finish_batch().await
}

/// Resolve the key right when the editor receives it, including remapped
/// Unicode keysyms. Only used while the Pill owns keyboard focus.
pub(crate) fn editor_symbol(conn: &RustConnection, code: u8, state: KeyButMask) -> XResult<u32> {
    let mapping = conn.get_keyboard_mapping(code, 1)?.reply()?;
    let base = mapping.keysyms[0];
    let shifted = state.contains(KeyButMask::SHIFT)
        ^ (state.contains(KeyButMask::LOCK)
            && char::from_u32(base).is_some_and(char::is_alphabetic));
    Ok(if shifted {
        mapping
            .keysyms
            .get(1)
            .copied()
            .filter(|&v| v != 0)
            .unwrap_or(base)
    } else {
        base
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_uses_x11_keysym_encoding() {
        assert_eq!(symbol("CTRL"), Some(0xffe3));
        assert_eq!(symbol("F12"), Some(0xffc9));
        assert_eq!(symbol("F25"), None);
        assert_eq!(char_symbol('é'), 0xe9);
        assert_eq!(char_symbol('界'), 0x0100754c);
    }
}
