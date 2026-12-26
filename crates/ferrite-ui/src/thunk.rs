//! [`Draw`]: a drawing closure handed to [`crate::canvas`]'s one-copy bodies without a `dyn` vtable.
//!
//! Its own module, not `canvas`: the call function is named after the closure, and `firmware/memory.x` puts
//! `canvas::Band`'s code (anything named `canvas` .. `Band`) in fast flash, where the callers' closures don't belong.
use crate::canvas::Band;

/// A drawing to run, in place of `&mut dyn FnMut(&mut Band)`: the closure's address and one function that calls
/// it. A `dyn`'s vtable is 20 bytes of flash per closure type, one for each of the 150-odd [`crate::canvas::banded`] callers.
pub(crate) struct Draw<'a> {
    p: *mut (),
    f: unsafe fn(*mut (), &mut Band),
    _l: core::marker::PhantomData<&'a mut ()>,
}

impl<'a> Draw<'a> {
    #[inline(always)]
    pub(crate) fn new<F: FnMut(&mut Band)>(d: &'a mut F) -> Self {
        /// SAFETY (the caller's): `p` is the `&mut F` that [`Draw::new`] took, borrowed for as long as the `Draw`.
        unsafe fn call<F: FnMut(&mut Band)>(p: *mut (), b: &mut Band) {
            // SAFETY: see above; `Draw` hands it out only through `&mut self`, so never twice at once.
            unsafe { (*p.cast::<F>())(b) }
        }
        Draw { p: (d as *mut F).cast(), f: call::<F>, _l: core::marker::PhantomData }
    }

    #[inline(always)]
    pub(crate) fn run(&mut self, b: &mut Band) {
        // SAFETY: `p` and `f` come from one `new`, whose borrow lives as long as `self`.
        unsafe { (self.f)(self.p, b) }
    }
}
