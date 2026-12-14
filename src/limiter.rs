use ratelimit::Handle;
use std::{thread, time::Duration};

use crate::constants::*;

/// Rate limiter with one token per CPU and the global RPC delay as its interval.
pub fn create_default_rate_limiter() -> Handle {
    create_rate_limiter_with_capacity(num_cpus::get() as u32, *RPC_DELAY_NS.read().unwrap())
}

/// Rate limiter that adds one token every `delay` nanoseconds, up to 1000 tokens.
pub fn create_rate_limiter(delay: u32) -> Handle {
    create_rate_limiter_with_capacity(1000, delay)
}

/// Rate limiter that adds one token every `delay` nanoseconds, up to `capacity` tokens.
/// The limiter runs on its own thread for the rest of the process.
pub fn create_rate_limiter_with_capacity(capacity: u32, delay: u32) -> Handle {
    let mut limiter = ratelimit::Builder::new()
        .capacity(capacity)
        .quantum(1)
        .interval(Duration::new(0, delay))
        .build();

    let handle = limiter.make_handle();
    thread::spawn(move || {
        limiter.run();
    });
    handle
}
