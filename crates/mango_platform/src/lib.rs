//! # mango_platform
//!
//! Window management, input handling, and platform abstractions.
//! This crate owns the `winit` event loop and `softbuffer` surface.

#![allow(clippy::too_many_arguments)]

pub mod clipboard;
#[cfg(feature = "gpu")]
pub mod gpu;
pub mod input;
pub mod window;

#[cfg(feature = "gpu")]
pub use gpu::{GpuCompositor, QuadVertex};
pub use window::{PixelBuffer, WindowSurface, create_window};
