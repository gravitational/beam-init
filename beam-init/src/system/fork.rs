#[doc(hidden)] // Exported for use by macro
pub struct DropBomb;

impl Drop for DropBomb {
    fn drop(&mut self) {
        std::process::abort();
    }
}

// This is a macro rather than function call to allow rustc to know that code
// running in the fork will never return and thus can drop pipes that the parent
// still needs to access later.
//
/// Fork our process. The passed closure may not return. Returns `io::Result<pid_t>`.
///
/// # Safety
///
/// Unless the process is single threaded, only async-signal-safe functions may
/// be called inside the passed closure.
#[macro_export]
macro_rules! unsafe_fork {
    ([$($parent:ident => $child:ident),* $(,)?] $f:expr) => {{
        let mut f = $f;
        match $crate::system::cerr(libc::fork()) {
            Ok(0) => {
                // Ensure we never unwind out of this function in the forked process
                let _bomb = $crate::system::fork::DropBomb;

                $(drop($parent);)*

                // Ensure that the provided closure diverges.
                match f($($child),*) {}
            }
            res => {
                $(drop($child);)*
                res
            }
        }
    }};
}
pub use unsafe_fork;
