//! Engine-agnostic `OpState` compatibility layer.
//!
//! When built with the `v8` feature, re-exports `deno_core::OpState` directly.
//! When built with the `quickjs` feature (e.g., on 32-bit ARMv6 / Raspberry Pi Zero),
//! provides a lightweight `TypeMap`-backed `OpState` with the same API so all
//! DOM and Web API ops share a single implementation.

#[cfg(feature = "v8")]
pub use deno_core::OpState;

#[cfg(all(feature = "quickjs", not(feature = "v8")))]
mod qjs_state {
    use std::any::{Any, TypeId};
    use std::collections::HashMap;

    #[derive(Default)]
    pub struct OpState {
        map: HashMap<TypeId, Box<dyn Any>>,
    }

    impl OpState {
        pub fn new() -> Self {
            Self {
                map: HashMap::new(),
            }
        }

        pub fn put<T: 'static>(&mut self, val: T) {
            self.map.insert(TypeId::of::<T>(), Box::new(val));
        }

        pub fn borrow<T: 'static>(&self) -> &T {
            self.try_borrow::<T>()
                .expect("OpState missing requested type")
        }

        pub fn borrow_mut<T: 'static>(&mut self) -> &mut T {
            self.try_borrow_mut::<T>()
                .expect("OpState missing requested type")
        }

        pub fn try_borrow<T: 'static>(&self) -> Option<&T> {
            self.map
                .get(&TypeId::of::<T>())
                .and_then(|v| v.downcast_ref::<T>())
        }

        pub fn try_borrow_mut<T: 'static>(&mut self) -> Option<&mut T> {
            self.map
                .get_mut(&TypeId::of::<T>())
                .and_then(|v| v.downcast_mut::<T>())
        }
    }
}

#[cfg(all(feature = "quickjs", not(feature = "v8")))]
pub use qjs_state::OpState;
