// Copyright © 2021 Intel Corporation
//
// SPDX-License-Identifier: Apache-2.0
//

use crate::ActivateError;
use std::{panic::AssertUnwindSafe, thread};
use vmm_sys_util::eventfd::EventFd;

pub(crate) fn spawn_virtio_thread<F>(
    name: &str,
    exit_evt: EventFd,
    f: F,
) -> Result<(), ActivateError>
where
    F: FnOnce(),
    F: Send + 'static,
{
    let thread_name = name.to_string();

    thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            std::panic::catch_unwind(AssertUnwindSafe(f))
                .or_else(|_| {
                    error!("{} thread panicked", thread_name);
                    exit_evt.write(1)
                })
                .ok();
        })
        .map(|_| ())
        .map_err(|e| {
            error!("Failed to spawn thread for {}: {}", name, e);
            ActivateError::ThreadSpawn(e)
        })
}
