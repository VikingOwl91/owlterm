//! A slow network in front of a daemon: passes datagrams on after a while,
//! or keeps them until it is told to let them through.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Slow {
    pub addr: String,
    held: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Slow {
    /// In front of the daemon at `to`, each way takes `delay`. For one
    /// window.
    pub fn new(to: &str, delay: Duration) -> Slow {
        let front = UdpSocket::bind("127.0.0.1:0").unwrap();
        let back = UdpSocket::bind("127.0.0.1:0").unwrap();
        let slow = Slow {
            addr: front.local_addr().unwrap().to_string(),
            held: Arc::default(),
            done: Arc::default(),
        };
        let daemon = Arc::new(Mutex::new(Some(to.parse().unwrap())));
        let window = Arc::default();
        slow.passes(&front, &back, &window, &daemon, delay);
        slow.passes(&back, &front, &daemon, &window, delay);
        slow
    }

    /// Passes on what `from` gets, through `to` to the address `there`. The
    /// sender's goes into `here`.
    fn passes(
        &self,
        from: &UdpSocket,
        to: &UdpSocket,
        here: &Arc<Mutex<Option<SocketAddr>>>,
        there: &Arc<Mutex<Option<SocketAddr>>>,
        delay: Duration,
    ) {
        let (from, to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
        let (here, there) = (here.clone(), there.clone());
        let (held, done) = (self.held.clone(), self.done.clone());
        from.set_read_timeout(Some(Duration::from_millis(2)))
            .unwrap();
        std::thread::spawn(move || {
            let mut waiting = VecDeque::new();
            let mut data = [0; 65536];
            while !done.load(Ordering::Relaxed) {
                if let Ok((n, sender)) = from.recv_from(&mut data) {
                    *here.lock().unwrap() = Some(sender);
                    waiting.push_back((Instant::now() + delay, data[..n].to_vec()));
                }
                while !held.load(Ordering::Relaxed)
                    && let Some((_, data)) = waiting.pop_front_if(|(at, _)| *at <= Instant::now())
                {
                    if let Some(there) = *there.lock().unwrap() {
                        let _ = to.send_to(&data, there);
                    }
                }
            }
        });
    }

    /// Nothing gets through while `during` runs, and all of it afterwards.
    pub fn holds(&self, during: impl FnOnce()) {
        self.held.store(true, Ordering::Relaxed);
        during();
        self.held.store(false, Ordering::Relaxed);
    }
}

impl Drop for Slow {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}
