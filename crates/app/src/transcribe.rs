//! Pure state model for the voice-message transcription button and reveal region.
//!
//! Text lives in `AppView::transcripts` once a result arrives; hiding it only toggles
//! `AppView::transcript_open`, so collapsing and reopening never asks the server again.

/// What the transcription control of one voice bubble is doing right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranscribeUi {
    /// Never transcribed (or unknown): offer «Расшифровать».
    Idle,
    /// A request is in flight: button disabled with «Расшифровка…» and a spinner.
    Loading,
    /// Text is available and shown: button offers «Скрыть текст».
    Open,
    /// Text is available but hidden by the user: button offers «Показать текст».
    Collapsed,
    /// A request finished without text: inline hint plus enabled «Повторить».
    Failed,
}

/// Derive the button state. Loading depends ONLY on the in-flight flag, never on a lingering
/// server status code: a late status `0` after retries or a network failure must never leave
/// the bubble stuck on «Расшифровка…».
pub(crate) fn state(
    in_flight: bool,
    text_present: bool,
    open: bool,
    has_entry: bool,
) -> TranscribeUi {
    if in_flight {
        TranscribeUi::Loading
    } else if text_present {
        if open {
            TranscribeUi::Open
        } else {
            TranscribeUi::Collapsed
        }
    } else if has_entry {
        TranscribeUi::Failed
    } else {
        TranscribeUi::Idle
    }
}

/// Visible label of the button.
pub(crate) fn button_label(ui: TranscribeUi) -> &'static str {
    match ui {
        TranscribeUi::Idle => "Расшифровать",
        TranscribeUi::Loading => "Расшифровка…",
        TranscribeUi::Open => "Скрыть текст",
        TranscribeUi::Collapsed => "Показать текст",
        TranscribeUi::Failed => "Повторить",
    }
}

/// Short inline explanation shown next to the button, if any.
pub(crate) fn hint(ui: TranscribeUi, status: Option<i8>) -> Option<&'static str> {
    match ui {
        TranscribeUi::Failed => {
            if status == Some(3) {
                Some("Голосовое ещё обрабатывается")
            } else {
                Some("Не удалось расшифровать")
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_lifecycle_and_local_show_hide() {
        // Fresh message, never asked.
        assert_eq!(state(false, false, false, false), TranscribeUi::Idle);
        assert_eq!(button_label(TranscribeUi::Idle), "Расшифровать");
        // User clicked: in flight wins over everything.
        assert_eq!(state(true, false, false, false), TranscribeUi::Loading);
        // Text arrived: auto-opens.
        assert_eq!(state(false, true, true, true), TranscribeUi::Open);
        assert_eq!(button_label(TranscribeUi::Open), "Скрыть текст");
        // User hid text: stays available locally, still same text_present = true.
        assert_eq!(state(false, true, false, true), TranscribeUi::Collapsed);
        assert_eq!(button_label(TranscribeUi::Collapsed), "Показать текст");
    }

    #[test]
    fn failures_and_stale_status_zero_never_stick_in_loading() {
        // Network failure / server status 2 with an entry and no text -> retry offered.
        assert_eq!(state(false, false, false, true), TranscribeUi::Failed);
        assert_eq!(
            hint(TranscribeUi::Failed, Some(2)),
            Some("Не удалось расшифровать")
        );
        assert_eq!(button_label(TranscribeUi::Failed), "Повторить");
        // Leftover server status 0 after retries exhausted must not mean "loading".
        assert_eq!(state(false, false, false, true), TranscribeUi::Failed);
        assert_ne!(state(false, false, false, true), TranscribeUi::Loading);
        assert_eq!(
            hint(TranscribeUi::Failed, Some(3)),
            Some("Голосовое ещё обрабатывается")
        );
        // Hint never shows under an already visible text or while idle.
        assert_eq!(hint(TranscribeUi::Open, Some(1)), None);
        assert_eq!(hint(TranscribeUi::Idle, None), None);
    }
}
