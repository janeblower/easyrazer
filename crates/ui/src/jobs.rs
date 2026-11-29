//! Service calls off the window's thread: the device lock can be held for seconds by a read.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::service::Service;

use crate::app::App;

/// What to do with a call's result, on the window's thread.
pub type Done = Box<dyn FnOnce(&mut App) + Send>;

#[derive(Clone)]
pub struct Jobs {
    service: Arc<Service>,
    /// Bumped when the connection to the service drops or comes back.
    generation: Arc<AtomicU64>,
    tx: Sender<Done>,
    ctx: egui::Context,
}

impl Jobs {
    pub fn new(service: Arc<Service>, ctx: egui::Context) -> (Self, Receiver<Done>) {
        let (tx, rx) = channel();
        (Self { service, generation: Arc::default(), tx, ctx }, rx)
    }

    pub fn service(&self) -> &Service {
        &self.service
    }

    pub fn shared(&self) -> Arc<Service> {
        self.service.clone()
    }

    pub fn next_generation(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Runs `work` on its own thread and hands its result to `then` on the window's thread.
    pub fn run<T: Send + 'static>(&self, work: impl FnOnce(&Service) -> T + Send + 'static, then: impl FnOnce(&mut App, T) + Send + 'static) {
        let (service, tx, ctx) = (self.service.clone(), self.tx.clone(), self.ctx.clone());
        let (generation, started) = (self.generation.clone(), self.generation.load(Ordering::Relaxed));
        std::thread::spawn(move || {
            let r = work(&service);
            let _ = tx.send(Box::new(move |app: &mut App| {
                // Flags and data still follow the result; only its errors are kept quiet.
                app.stale_job = generation.load(Ordering::Relaxed) != started;
                then(app, r);
                app.stale_job = false;
            }));
            ctx.request_repaint();
        });
    }

    /// Makes the window run its logic again after `delay`, even while hidden.
    pub fn wake_after(&self, delay: std::time::Duration) {
        self.ctx.request_repaint_after(delay);
    }
}
