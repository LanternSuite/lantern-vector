//! The accessibility settings of Windows that the framework's reader does not report: a contrast theme that is on
//! (Settings › Accessibility › Contrast themes) and the text size (Settings › Accessibility › Text size). They are read
//! once, as the window starts. The other systems' settings come through the framework's reader.

use lantern_vector_ui_egui::theme::OsAccess;

/// The settings as they are now; nothing asked for where they cannot be read.
#[cfg(windows)]
pub fn read() -> OsAccess {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};

    let user = RegKey::predef(HKEY_CURRENT_USER);
    let open = |path: &str| user.open_subkey_with_flags(path, KEY_READ).ok();
    let flags = open(r"Control Panel\Accessibility\HighContrast").and_then(|key| key.get_value::<String, _>("Flags").ok());
    let percent = open(r"Software\Microsoft\Accessibility").and_then(|key| key.get_value::<u32, _>("TextScaleFactor").ok());
    OsAccess { high_contrast: flags.is_some_and(|flags| contrast_on(&flags)), text_scale: percent.and_then(text_scale) }
}

#[cfg(not(windows))]
pub fn read() -> OsAccess {
    OsAccess::default()
}

/// Whether the `Flags` of the HighContrast key, a number written as text, have the bit of a contrast theme that is on.
#[cfg(any(windows, test))]
fn contrast_on(flags: &str) -> bool {
    const ON: u32 = 1;
    flags.trim().parse::<u32>().is_ok_and(|flags| flags & ON != 0)
}

/// The text size of `percent`, which Windows sets from 100 to 225; `None` at 100 and for any other number.
#[cfg(any(windows, test))]
fn text_scale(percent: u32) -> Option<f32> {
    (101..=225).contains(&percent).then(|| percent as f32 / 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_flags_tell_a_contrast_theme_that_is_on() {
        assert!(contrast_on("127") && contrast_on(" 1 "));
        assert!(!contrast_on("126") && !contrast_on("") && !contrast_on("on"));
    }

    #[test]
    fn the_text_size_is_a_scale_when_it_is_larger_than_normal() {
        assert_eq!(text_scale(150), Some(1.5));
        assert_eq!((text_scale(100), text_scale(0), text_scale(4000)), (None, None, None));
    }
}
