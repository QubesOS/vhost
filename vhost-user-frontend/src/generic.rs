// Copyright 2022 Linaro Ltd. All Rights Reserved.
//          Viresh Kumar <viresh.kumar@linaro.org>
//
// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Mutex};

use vhost::vhost_user::message::{
    VhostUserConfigFlags, VhostUserProtocolFeatures, VhostUserVirtioFeatures,
};
use vhost::vhost_user::VhostUserFrontend;
use virtio_queue::Queue;
use vmm_sys_util::eventfd::EventFd;

use crate::{
    spawn_virtio_thread, ActivateResult, Error, GuestRegion, Result, VhostUserCommon,
    VhostUserConfig, VhostUserHandle, VirtioCommon, VirtioDevice, VirtioDeviceType,
    VirtioInterrupt, GM,
};

const MIN_NUM_QUEUES: usize = 1;

pub struct Generic {
    common: VirtioCommon,
    vu_common: VhostUserCommon,
    id: String,
    guest_memory: Option<GM>,
    exit_evt: EventFd,
    device_features: u64,
    name: String,
}

impl Generic {
    /// Create a new vhost-user device
    pub fn new(
        vu_cfg: VhostUserConfig,
        exit_evt: EventFd,
        device_type: VirtioDeviceType,
    ) -> Result<Generic> {
        let num_queues = vu_cfg.num_queues;

        let vu =
            VhostUserHandle::connect_vhost_user(false, &vu_cfg.socket, num_queues as u64, false)?;
        let device_features = vu.device_features()?;

        Ok(Generic {
            common: VirtioCommon {
                device_type: device_type as u32,
                queue_sizes: vec![vu_cfg.queue_size; num_queues],
                avail_features: 0,
                acked_features: 0,
                min_queues: MIN_NUM_QUEUES as u16,
                ..Default::default()
            },
            vu_common: VhostUserCommon {
                vu: Some(Arc::new(Mutex::new(vu))),
                acked_protocol_features: 0,
                socket_path: vu_cfg.socket,
                vu_num_queues: num_queues,
                ..Default::default()
            },
            id: "generic_device".to_string(),
            guest_memory: None,
            exit_evt,
            device_features,
            name: String::from(device_type),
        })
    }

    pub fn device_features(&self) -> u64 {
        self.device_features
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn negotiate_features(
        &mut self,
        avail_features: u64,
        avail_protocol_features: VhostUserProtocolFeatures,
    ) -> Result<(u64, u64)> {
        let mut vu = self.vu_common.vu.as_ref().unwrap().lock().unwrap();
        let avail_protocol_features = avail_protocol_features
            | VhostUserProtocolFeatures::MQ
            | VhostUserProtocolFeatures::CONFIG
            | VhostUserProtocolFeatures::REPLY_ACK;

        // Virtio spec says following for VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits():
        //
        // Bit 30 is used by qemu’s implementation to check for experimental early versions of
        // virtio which did not perform correct feature negotiation, and SHOULD NOT be negotiated.
        //
        // And so Linux clears it in available features. Lets set it forcefully here to make things
        // work.

        let avail_features = avail_features | VhostUserVirtioFeatures::PROTOCOL_FEATURES.bits();

        let (acked_features, acked_protocol_features) =
            vu.negotiate_features_vhost_user(avail_features, avail_protocol_features)?;

        let backend_num_queues =
            if acked_protocol_features & VhostUserProtocolFeatures::MQ.bits() != 0 {
                vu.socket_handle()
                    .get_queue_num()
                    .map_err(Error::VhostUserGetQueueMaxNum)? as usize
            } else {
                MIN_NUM_QUEUES
            };

        if self.vu_common.vu_num_queues > backend_num_queues {
            error!("vhost-user-device requested too many queues ({}) since the backend only supports {}\n",
                self.vu_common.vu_num_queues, backend_num_queues);
            return Err(Error::BadQueueNum);
        }

        self.common.acked_features = acked_features;
        self.vu_common.acked_protocol_features = acked_protocol_features;

        Ok((acked_features, acked_protocol_features))
    }
}

impl Drop for Generic {
    fn drop(&mut self) {
        if let Some(kill_evt) = self.common.kill_evt.take() {
            if let Err(e) = kill_evt.write(1) {
                error!("failed to kill vhost-user device: {:?}", e);
            }
        }
    }
}

impl VirtioDevice for Generic {
    fn device_type(&self) -> u32 {
        self.common.device_type
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &self.common.queue_sizes
    }

    fn features(&self) -> u64 {
        self.common.avail_features
    }

    fn ack_features(&mut self, value: u64) {
        self.common.ack_features(value)
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut vu = self.vu_common.vu.as_ref().unwrap().lock().unwrap();
        let len = data.len();
        let config_space: Vec<u8> = vec![0u8; len];
        let Ok((_, config_space)) = vu.socket_handle().get_config(
            offset as u32,
            len as u32,
            VhostUserConfigFlags::WRITABLE,
            config_space.as_slice(),
        ) else {
            error!("Could not read_config, socket's dead!");
            let _ = self.exit_evt.write(1);
            return;
        };

        data.copy_from_slice(config_space.as_slice());
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        let mut vu = self.vu_common.vu.as_ref().unwrap().lock().unwrap();
        let Ok(()) =
            vu.socket_handle()
                .set_config(offset as u32, VhostUserConfigFlags::WRITABLE, data)
        else {
            error!("Could not write_config, socket's dead!");
            let _ = self.exit_evt.write(1);
            return;
        };
    }

    fn activate(
        &mut self,
        mem: GM,
        interrupt: Arc<dyn VirtioInterrupt>,
        queues: Vec<(usize, Queue, EventFd)>,
    ) -> ActivateResult {
        self.common.activate(&queues, &interrupt)?;
        self.guest_memory = Some(mem.clone());

        let kill_evt = self.common.kill_evt.as_ref().unwrap().try_clone().unwrap();

        let mut handler = self.vu_common.activate(
            mem,
            queues,
            interrupt,
            self.common.acked_features,
            kill_evt,
        )?;

        let exit_evt = self.exit_evt.try_clone().unwrap();
        spawn_virtio_thread(&self.id, exit_evt.try_clone().unwrap(), move || {
            if let Err(e) = handler.run() {
                error!("Error running worker: {:?}", e);
                let _ = exit_evt.write(1);
            }
        })?;

        Ok(())
    }

    fn reset(&mut self) -> Option<Arc<dyn VirtioInterrupt>> {
        if let Some(vu) = &self.vu_common.vu {
            if let Err(e) = vu.lock().unwrap().reset_vhost_user() {
                error!("Failed to reset vhost-user daemon: {:?}", e);
                return None;
            }
        }

        self.common.reset()
    }

    fn shutdown(&mut self) {
        self.vu_common.shutdown()
    }

    fn add_memory_region(
        &mut self,
        region: &Arc<GuestRegion>,
    ) -> std::result::Result<Option<u64>, Error> {
        self.vu_common.add_memory_region(&self.guest_memory, region)
    }
}
