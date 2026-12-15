//! Windows backend. **Not yet run on a real Windows machine**: it is written
//! against the documented Win32 APIs and type-checked by cross-compiling, but
//! nothing here has executed on Windows.
//!
//! It does not create a display driver. It *claims* a spare monitor from a
//! virtual-display (indirect display) driver that the user has installed
//! (for example the open-source "Virtual Display Driver"), attaches it to the
//! desktop at the device's size, and detaches it again afterwards.
//!
//! * capture: Direct3D desktop duplication of that monitor (done by the host's
//!   GStreamer pipeline from the monitor handle we return)
//! * input: `InjectTouchInput` for fingers, `SendInput` for pointer/pen

#[cfg(windows)]
mod imp;

#[cfg(windows)]
pub use imp::WindowsBackend;
