//! Helpers shared by the inline headless UI tests.

use futures::FutureExt as _;
use gpui_kit::{Result, Task, TestAppContext};

/// Reads the result of a window-opening task once the test executor has run it.
pub(crate) trait WaitForWindow<T> {
    fn wait(self, cx: &TestAppContext) -> T;
}

impl<T: 'static> WaitForWindow<T> for Task<Result<T>> {
    fn wait(self, cx: &TestAppContext) -> T {
        cx.run_until_parked();
        self.now_or_never()
            .expect("opening a window did not finish")
            .expect("failed to open a window")
    }
}
