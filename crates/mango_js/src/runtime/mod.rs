#[cfg(feature = "v8")]
pub mod context;
pub mod events;
#[cfg(feature = "v8")]
pub mod execution;
#[cfg(feature = "v8")]
pub mod module_loader;
#[cfg(all(feature = "quickjs", not(feature = "v8")))]
pub mod quickjs_runtime;
pub mod state;

#[cfg(test)]
mod tests;

#[cfg(feature = "v8")]
pub use context::{EventModifiers, JsRuntime, ensure_tokio_runtime};
#[cfg(feature = "v8")]
pub use module_loader::MangoModuleLoader;

#[cfg(all(feature = "quickjs", not(feature = "v8")))]
pub use quickjs_runtime::{EventModifiers, JsRuntime, MangoModuleLoader, ensure_tokio_runtime};
