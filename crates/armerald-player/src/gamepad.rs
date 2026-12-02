//! Optional Xbox-compatible gamepad input through the Windows XInput API.
//!
//! The project builds with the GNU Windows toolchain, where the `windows`/`gilrs` crates pull
//! import libraries that need `dlltool`; XInput is loaded from its system DLL directly instead.
//! Controllers are optional: without one, [`Gamepad::keys`] is always zero.

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;
    use std::ptr;

    use armerald_rt::{
        KEY_A, KEY_B, KEY_DOWN, KEY_L, KEY_LEFT, KEY_R, KEY_RIGHT, KEY_SELECT, KEY_START, KEY_UP,
    };

    type Hmodule = *mut c_void;
    type XInputGetState = unsafe extern "system" fn(u32, *mut XInputState) -> u32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const u8) -> Hmodule;
        fn GetProcAddress(module: Hmodule, name: *const u8) -> *const c_void;
        fn FreeLibrary(module: Hmodule) -> i32;
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputGamepad {
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputState {
        packet_number: u32,
        gamepad: XInputGamepad,
    }

    const DPAD_UP: u16 = 0x0001;
    const DPAD_DOWN: u16 = 0x0002;
    const DPAD_LEFT: u16 = 0x0004;
    const DPAD_RIGHT: u16 = 0x0008;
    const START: u16 = 0x0010;
    const BACK: u16 = 0x0020;
    const LEFT_SHOULDER: u16 = 0x0100;
    const RIGHT_SHOULDER: u16 = 0x0200;
    const A: u16 = 0x1000;
    const B: u16 = 0x2000;
    const STICK_DEADZONE: i16 = 12_000;
    const TRIGGER_THRESHOLD: u8 = 30;

    /// A loaded XInput entry point. The module stays loaded until the value is dropped.
    pub struct Gamepad {
        module: Hmodule,
        get_state: Option<XInputGetState>,
    }

    impl Gamepad {
        /// Loads the first available XInput DLL; returns an inert gamepad if none is present.
        #[must_use]
        pub fn new() -> Self {
            for name in [
                b"xinput1_4.dll\0".as_slice(),
                b"xinput1_3.dll\0".as_slice(),
                b"xinput9_1_0.dll\0".as_slice(),
            ] {
                // SAFETY: the name is a valid NUL-terminated byte string; the returned handle is
                // checked and later released in Drop.
                let module = unsafe { LoadLibraryA(name.as_ptr()) };
                if module.is_null() {
                    continue;
                }
                let symbol = b"XInputGetState\0".as_slice();
                // SAFETY: `module` is a live library handle and `symbol` is NUL-terminated.
                let procedure = unsafe { GetProcAddress(module, symbol.as_ptr()) };
                if procedure.is_null() {
                    // SAFETY: `module` came from LoadLibraryA and is no longer needed.
                    unsafe { FreeLibrary(module) };
                    continue;
                }
                // SAFETY: XInputGetState has the documented `(dwUserIndex, pState)` signature.
                let get_state =
                    unsafe { std::mem::transmute::<*const c_void, XInputGetState>(procedure) };
                return Self {
                    module,
                    get_state: Some(get_state),
                };
            }
            Self {
                module: ptr::null_mut(),
                get_state: None,
            }
        }

        /// Returns the keypad bits currently held on the first connected controller.
        #[must_use]
        pub fn keys(&self) -> u16 {
            let Some(get_state) = self.get_state else {
                return 0;
            };
            for index in 0..4 {
                let mut state = XInputState::default();
                // SAFETY: the pointer is valid for one XInputState; the function only writes it.
                let result = unsafe { get_state(index, &mut state) };
                if result == 0 {
                    return map_buttons(state.gamepad);
                }
            }
            0
        }
    }

    impl Drop for Gamepad {
        fn drop(&mut self) {
            if !self.module.is_null() {
                // SAFETY: the handle was returned by LoadLibraryA and is released exactly once.
                unsafe { FreeLibrary(self.module) };
            }
        }
    }

    fn map_buttons(pad: XInputGamepad) -> u16 {
        let mut keys = 0;
        if pad.buttons & DPAD_UP != 0 || pad.thumb_ly > STICK_DEADZONE {
            keys |= KEY_UP;
        }
        if pad.buttons & DPAD_DOWN != 0 || pad.thumb_ly < -STICK_DEADZONE {
            keys |= KEY_DOWN;
        }
        if pad.buttons & DPAD_LEFT != 0 || pad.thumb_lx < -STICK_DEADZONE {
            keys |= KEY_LEFT;
        }
        if pad.buttons & DPAD_RIGHT != 0 || pad.thumb_lx > STICK_DEADZONE {
            keys |= KEY_RIGHT;
        }
        if pad.buttons & A != 0 {
            keys |= KEY_A;
        }
        if pad.buttons & B != 0 {
            keys |= KEY_B;
        }
        if pad.buttons & START != 0 {
            keys |= KEY_START;
        }
        if pad.buttons & BACK != 0 {
            keys |= KEY_SELECT;
        }
        if pad.buttons & LEFT_SHOULDER != 0 || pad.left_trigger > TRIGGER_THRESHOLD {
            keys |= KEY_L;
        }
        if pad.buttons & RIGHT_SHOULDER != 0 || pad.right_trigger > TRIGGER_THRESHOLD {
            keys |= KEY_R;
        }
        keys
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn buttons_and_sticks_map_to_gba_keys() {
            let pad = XInputGamepad {
                buttons: A | B | START | BACK | DPAD_LEFT,
                ..XInputGamepad::default()
            };
            assert_eq!(
                map_buttons(pad),
                KEY_A | KEY_B | KEY_START | KEY_SELECT | KEY_LEFT
            );

            let pad = XInputGamepad {
                thumb_ly: 20_000,
                thumb_lx: -20_000,
                ..XInputGamepad::default()
            };
            assert_eq!(map_buttons(pad), KEY_UP | KEY_LEFT);

            let pad = XInputGamepad {
                buttons: LEFT_SHOULDER | RIGHT_SHOULDER,
                left_trigger: 100,
                ..XInputGamepad::default()
            };
            assert_eq!(map_buttons(pad), KEY_L | KEY_R);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    /// Inert gamepad used on platforms without the XInput backend.
    pub struct Gamepad;

    impl Gamepad {
        /// No controller on this platform yet.
        #[must_use]
        pub const fn new() -> Self {
            Self
        }

        /// Always zero.
        #[must_use]
        pub const fn keys(&self) -> u16 {
            0
        }
    }
}

pub use imp::Gamepad;
