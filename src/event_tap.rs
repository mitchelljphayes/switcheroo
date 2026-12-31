use crate::config::Modifier;
use crate::engine::{Action, Engine};
use crate::keycode::{KeyCode, Modifiers};
use crate::macos_ffi;
use core_foundation::runloop::CFRunLoop;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, EventField,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use log::{info, warn};
use std::cell::RefCell;

fn replacement_flags(
    mut flags: CGEventFlags,
    key: KeyCode,
    strip: Option<Modifier>,
) -> CGEventFlags {
    // 同时移除 macOS 的左右修饰键标志，保留其他按键的状态。
    let mask = match strip {
        Some(Modifier::Ctrl) => CGEventFlags::CGEventFlagControl.bits() | 0x2001,
        Some(Modifier::Shift) => CGEventFlags::CGEventFlagShift.bits() | 0x0006,
        Some(Modifier::Option) => CGEventFlags::CGEventFlagAlternate.bits() | 0x0060,
        Some(Modifier::Cmd) => CGEventFlags::CGEventFlagCommand.bits() | 0x0018,
        None => 0,
    };
    flags.remove(CGEventFlags::from_bits_retain(mask));

    if matches!(key, KeyCode::HOME | KeyCode::END) {
        flags.insert(CGEventFlags::CGEventFlagSecondaryFn);
    }
    flags
}

/// Post a synthetic key tap (keyDown + keyUp) for the given keycode.
/// For `caps_lock`, uses `IOKit` to toggle the system caps lock state.
fn post_key_tap(proxy: core_graphics::event::CGEventTapProxy, keycode: KeyCode) {
    if keycode == KeyCode::CAPS_LOCK {
        if let Err(e) = macos_ffi::toggle_caps_lock() {
            log::error!("Failed to toggle caps lock: {e}");
        }
        return;
    }

    let Ok(source) = CGEventSource::new(CGEventSourceStateID::Private) else {
        log::error!("Failed to create CGEventSource for synthetic tap");
        return;
    };

    let flags = if keycode.is_function_key() {
        CGEventFlags::CGEventFlagSecondaryFn
    } else {
        CGEventFlags::empty()
    };

    match CGEvent::new_keyboard_event(source.clone(), keycode.0, true) {
        Ok(key_down) => {
            key_down.set_flags(flags);
            key_down.post_from_tap(proxy);
        }
        // Omit the keycode from the log to avoid leaking keystroke content
        // via error output (security review F9).
        Err(()) => log::error!("Failed to create synthetic key-down event"),
    }
    match CGEvent::new_keyboard_event(source, keycode.0, false) {
        Ok(key_up) => {
            key_up.set_flags(flags);
            key_up.post_from_tap(proxy);
        }
        Err(()) => log::error!("Failed to create synthetic key-up event"),
    }
}

/// Start the `CGEventTap` and run the event loop. This blocks forever.
pub fn run(engine: Engine) -> Result<(), String> {
    info!("Starting CGEventTap...");

    // RefCell because the callback is Fn (not FnMut), but we need mutability
    let engine_cell = RefCell::new(engine);

    let tap = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        vec![
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
        ],
        move |proxy, event_type, cg_event| {
            // If the tap gets disabled, just pass through
            if matches!(
                event_type,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                warn!("Event tap was disabled, re-enabling");
                return Some(cg_event.clone());
            }

            let keycode = KeyCode(
                cg_event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16,
            );
            let flags = cg_event.get_flags().bits();
            let modifiers = Modifiers::from_cg_flags(flags);

            let mut engine = engine_cell.borrow_mut();

            let action = match event_type {
                CGEventType::KeyDown => engine.on_key_down(keycode, modifiers),
                CGEventType::KeyUp => engine.on_key_up(keycode),
                CGEventType::FlagsChanged => engine.on_flags_changed(keycode, modifiers),
                _ => Action::Pass,
            };

            match action {
                Action::Pass => Some(cg_event.clone()),
                Action::Suppress => None,
                Action::Replace(new_keycode) | Action::ConditionalReplace(new_keycode, _) => {
                    let event = cg_event.clone();
                    event.set_integer_value_field(
                        EventField::KEYBOARD_EVENT_KEYCODE,
                        i64::from(new_keycode.0),
                    );

                    let strip = match action {
                        Action::ConditionalReplace(_, modifier) => Some(modifier),
                        _ => None,
                    };
                    event.set_flags(replacement_flags(cg_event.get_flags(), new_keycode, strip));

                    Some(event)
                }
                Action::EmitTap(tap_keycode) => {
                    // Suppress the original event (modifier key-up) and post
                    // a synthetic key tap instead
                    post_key_tap(proxy, tap_keycode);
                    // Still pass through the original flagsChanged so the modifier
                    // state updates correctly in the system
                    Some(cg_event.clone())
                }
            }
        },
    )
    .map_err(|()| {
        let message = "Failed to create CGEventTap. Check Switcheroo access in System Settings → Privacy & Security: \
                       System & App Protection Override (macOS 27.3+), Device Control and Data Access (27.0–27.2), \
                       or Accessibility (macOS 26 and earlier).";
        log::error!("{message}");
        message.to_string()
    })?;

    info!("CGEventTap created successfully");

    let loop_source = tap
        .mach_port
        .create_runloop_source(0)
        .map_err(|()| "Failed to create run loop source".to_string())?;

    macos_ffi::add_source_to_current_run_loop(&loop_source);

    tap.enable();

    info!("Event loop running — press Ctrl+C to stop");

    CFRunLoop::run_current();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_preserves_shift_and_adds_fn() {
        let shift = CGEventFlags::CGEventFlagShift;
        let input =
            shift | CGEventFlags::CGEventFlagControl | CGEventFlags::from_bits_retain(0x2001);
        for key in [KeyCode::HOME, KeyCode::END] {
            assert_eq!(
                replacement_flags(input, key, Some(Modifier::Ctrl)),
                shift | CGEventFlags::CGEventFlagSecondaryFn
            );
        }
        assert_eq!(replacement_flags(input, KeyCode::LEFT_ARROW, None), input);
    }
}
