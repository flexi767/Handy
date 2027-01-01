//! Short-lived macOS hotkeys for the nonactivating transcript chooser.
use super::ChoiceInput;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut, ShortcutState};
use tokio::sync::mpsc::Sender;

fn bindings(rows: usize) -> impl Iterator<Item = (Code, usize)> {
    use Code::*;
    [
        (Digit1, 0),
        (Digit2, 1),
        (Digit3, 2),
        (Enter, 0),
        (Numpad1, 0),
        (Numpad2, 1),
        (Numpad3, 2),
        (NumpadEnter, 0),
    ]
    .into_iter()
    .filter(move |&(_, index)| index < rows)
}

pub(super) struct ChoiceKeys {
    app: AppHandle,
    registered: Vec<Shortcut>,
}

impl ChoiceKeys {
    pub(super) fn register(
        app: &AppHandle,
        reply: &str,
        rows: usize,
        tx: &Sender<ChoiceInput>,
    ) -> Self {
        let mut keys = Self {
            app: app.clone(),
            registered: Vec::new(),
        };
        let Some(window) = app.get_webview_window("recording_overlay") else {
            return keys;
        };
        if !window.is_visible().unwrap_or(false) {
            return keys;
        }
        let manager = app.global_shortcut();
        let mut hints = vec![Vec::new(); rows];
        for (code, index) in bindings(rows) {
            let shortcut = Shortcut::new(None, code);
            if manager.is_registered(shortcut) {
                continue;
            }
            let tx = tx.clone();
            // Require a fresh press and wait for release so a held Return
            // cannot select a row on arrival or repeat into the paste target.
            let pressed = AtomicBool::new(false);
            let result = manager.on_shortcut(shortcut, move |_, _, event| {
                if event.state == ShortcutState::Pressed {
                    pressed.store(true, Ordering::Relaxed);
                } else if pressed.swap(false, Ordering::Relaxed) {
                    let _ = tx.try_send(ChoiceInput::Row(index));
                }
            });
            match result {
                Ok(()) => {
                    keys.registered.push(shortcut);
                    match code {
                        Code::Enter => hints[index].push("↵".to_owned()),
                        Code::Digit1 | Code::Digit2 | Code::Digit3 => {
                            hints[index].push((index + 1).to_string())
                        }
                        _ => {}
                    }
                }
                Err(error) => log::warn!("Could not register transcript key {code:?}: {error}"),
            }
        }
        let _ = window.emit(&format!("{reply}-keys"), hints);
        keys
    }
}

impl Drop for ChoiceKeys {
    fn drop(&mut self) {
        for shortcut in self.registered.drain(..) {
            if let Err(error) = self.app.global_shortcut().unregister(shortcut) {
                log::warn!("Could not release transcript key {shortcut:?}: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_keys_visibility_is_distinct_from_row_clicks() {
        let parse = |s: &str| serde_json::from_str::<ChoiceInput>(s);
        assert!(matches!(parse("true"), Ok(ChoiceInput::Visible(true))));
        assert!(matches!(parse("false"), Ok(ChoiceInput::Visible(false))));
        assert!(matches!(parse("0"), Ok(ChoiceInput::Row(0))));
        assert!(matches!(parse("1"), Ok(ChoiceInput::Row(1))));
        assert!(parse("-1").is_err());
    }

    #[test]
    fn transcript_keys_only_select_visible_rows() {
        use Code::*;
        assert_eq!(bindings(0).count(), 0);
        assert_eq!(
            bindings(2).collect::<Vec<_>>(),
            vec![
                (Digit1, 0),
                (Digit2, 1),
                (Enter, 0),
                (Numpad1, 0),
                (Numpad2, 1),
                (NumpadEnter, 0),
            ]
        );
        let keys: Vec<_> = bindings(3).collect();
        assert!(keys.contains(&(Digit3, 2)));
        assert!(keys.contains(&(Numpad3, 2)));
        assert_eq!(keys.len(), 8);
    }
}
