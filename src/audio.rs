// SPDX-License-Identifier: GPL-3.0-or-later
use crate::Services;

pub struct Audio {
    services: &'static Services,
    handle: u32,
}
impl Audio {
    pub fn open(services: &'static Services) -> Option<Self> {
        Some(Self {
            services,
            handle: services.streams.open(48000, 2, 1.)?,
        })
    }
    pub fn queued(&self) -> usize {
        self.services.streams.queued(self.handle)
    }
    pub fn write(&self, samples: &[f32]) {
        self.services.streams.write(self.handle, samples);
    }
    pub fn flush(&self) {
        let audio = &self.services.audio;
        unsafe { (audio.stream_flush)(audio.ctx, self.handle) };
    }
}
impl Drop for Audio {
    fn drop(&mut self) {
        self.services.streams.close(self.handle);
    }
}
