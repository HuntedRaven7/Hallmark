//! Shared accessibility primitives for interactive M7 elements (issue #133).
//!
//! Every interactive tab, lane, commit card and drag handle is wrapped through [`interactive`]
//! so it carries an ARIA role, a descriptive label, keyboard focusability and a visible focus
//! ring derived from the active [`PaintTokens`]. Drag targets also name their keyboard-only
//! equivalent in the accessible label so assistive technology can announce the alternative.

use rune::{Chord, El, KeyPlatform};

use crate::theme::{self, PaintTokens};

/// Applies the M7 accessibility baseline to an interactive element: semantic role, descriptive
/// label, keyboard focusability and a visible focus ring.
#[must_use]
pub fn interactive(el: El, role: &'static str, label: impl Into<String>, p: &PaintTokens) -> El {
    theme::focus_ring(el.role(role).label(label), p)
}

/// Accessible label for a drag handle, including its keyboard-only alternative.
#[must_use]
pub fn drag_handle_label(subject: &str, keyboard_alternative: &str) -> String {
    format!("Drag handle for {subject}; keyboard alternative: {keyboard_alternative}")
}

/// Wraps a drag handle with a button role, descriptive label, focusability and visible focus ring.
#[must_use]
pub fn drag_handle(
    el: El,
    subject: &str,
    keyboard_alternative: &str,
    p: &PaintTokens,
) -> El {
    interactive(
        el,
        "button",
        drag_handle_label(subject, keyboard_alternative),
        p,
    )
}

/// Formats an accessible command label with its platform-specific chord hint.
#[must_use]
pub fn shortcut_label(title: &str, chord: Chord, platform: KeyPlatform) -> String {
    format!("{title} ({})", chord.label_on(platform))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_handles_name_their_keyboard_alternative() {
        let label = drag_handle_label("lane main", "mod+alt+left / mod+alt+right");
        assert!(label.contains("lane main"));
        assert!(label.contains("keyboard alternative"));
        assert!(label.contains("mod+alt+left"));
    }

    #[test]
    fn shortcut_labels_use_platform_chord() {
        let chord: Chord = "mod+alt+l".parse().expect("valid chord");
        assert!(shortcut_label("Focus lane board", chord, KeyPlatform::Mac).ends_with("(⌥⌘L)"));
        assert!(
            shortcut_label("Focus lane board", chord, KeyPlatform::Linux)
                .ends_with("(Ctrl+Alt+L)")
        );
    }
}
