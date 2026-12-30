/// Logs the elapsed time to the calling Shard when dropped.
pub struct LogStopwatch {
    #[cfg(target_arch = "wasm32")]
    stopwatch_id: u32,
    #[cfg(not(target_arch = "wasm32"))]
    name: String,
    #[cfg(not(target_arch = "wasm32"))]
    start: std::time::Instant,
}

impl LogStopwatch {
    #[cfg(target_arch = "wasm32")]
    pub fn new(name: &str) -> Self {
        let name = name.as_bytes();
        let id = unsafe {
            spacetimedb_bindings_sys::raw::console_timer_start(name.as_ptr(), name.len())
        };
        Self { stopwatch_id: id }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            start: std::time::Instant::now(),
        }
    }

    pub fn end(self) {}
}

#[cfg(target_arch = "wasm32")]
impl std::ops::Drop for LogStopwatch {
    fn drop(&mut self) {
        unsafe {
            spacetimedb_bindings_sys::raw::console_timer_end(self.stopwatch_id);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for LogStopwatch {
    fn drop(&mut self) {
        log::info!("Timing span {:?}: {:?}", self.name, self.start.elapsed());
    }
}
