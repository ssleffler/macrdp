//! One virtual display for all connected clients (match_client_resolution):
//! everybody sees and controls the same desktop.
//!
//! The first client to connect sets the display's size; later ones get that
//! size whatever they asked for. When that client leaves, the size becomes
//! what the longest-connected remaining client asked for.

use anyhow::{Context, Result};
use macrdp_capture::virtual_display::VirtualDisplay;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::watch;

pub type Size = (u16, u16);

#[derive(Clone)]
pub struct SharedDisplay(Arc<Shared>);

struct Shared {
    members: Mutex<Members>,
    /// The session's size; None while nobody is connected
    size: watch::Sender<Option<Size>>,
    /// The display, kept alive by the sessions capturing it: it goes away
    /// with the last of them
    display: tokio::sync::Mutex<(Size, Weak<VirtualDisplay>)>,
}

/// The connected clients in arrival order, with the size each asked for
#[derive(Default)]
struct Members {
    next_id: u64,
    list: Vec<(u64, SocketAddr, Size)>,
}

impl Members {
    fn size(&self) -> Option<Size> {
        self.list.first().map(|&(_, _, wanted)| wanted)
    }
}

impl SharedDisplay {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            members: Mutex::default(),
            size: watch::Sender::new(None),
            display: tokio::sync::Mutex::new(((0, 0), Weak::new())),
        }))
    }

    /// A connecting client. It counts as connected from its first size request.
    pub fn join(&self, peer: SocketAddr) -> Membership {
        let mut members = self.0.members.lock().unwrap();
        members.next_id += 1;
        Membership { shared: self.clone(), id: members.next_id, peer }
    }

    pub fn size(&self) -> Option<Size> {
        *self.0.size.borrow()
    }

    /// The client whose requested size is in use
    pub fn size_setter(&self) -> Option<SocketAddr> {
        self.0.members.lock().unwrap().list.first().map(|&(_, peer, _)| peer)
    }

    fn update(&self, change: impl FnOnce(&mut Vec<(u64, SocketAddr, Size)>)) -> Option<Size> {
        let mut members = self.0.members.lock().unwrap();
        change(&mut members.list);
        let size = members.size();
        self.0.size.send_if_modified(|current| std::mem::replace(current, size) != size);
        size
    }
}

/// One client's place among the connected clients; leaves when dropped.
pub struct Membership {
    shared: SharedDisplay,
    id: u64,
    peer: SocketAddr,
}

impl Membership {
    /// Records the size this client asked for; returns the size it gets.
    pub fn request(&self, wanted: Size) -> Size {
        self.set(wanted, true)
    }

    /// Like `request`, for a client that never asked: keeps an earlier request.
    pub fn request_default(&self, wanted: Size) -> Size {
        self.set(wanted, false)
    }

    fn set(&self, wanted: Size, replace: bool) -> Size {
        let (id, peer) = (self.id, self.peer);
        self.shared
            .update(|list| match list.iter_mut().find(|m| m.0 == id) {
                Some(member) if replace => member.2 = wanted,
                Some(_) => {}
                None => list.push((id, peer, wanted)),
            })
            .unwrap_or(wanted)
    }

    /// The size in use, if any client is connected
    pub fn session_size(&self) -> Option<Size> {
        self.shared.size()
    }

    /// Tells when the session's size changes (the client that set it left)
    pub fn size_changes(&self) -> watch::Receiver<Option<Size>> {
        self.shared.0.size.subscribe()
    }

    /// The shared display at `size`, created if this is the first session to
    /// need it. Hold the result for as long as the display is captured.
    pub async fn display(&self, size: Size) -> Result<Arc<VirtualDisplay>> {
        let mut slot = self.shared.0.display.lock().await;
        if let (true, Some(display)) = (slot.0 == size, slot.1.upgrade()) {
            return Ok(display);
        }
        let (w, h) = (size.0 as u32, size.1 as u32);
        let display = tokio::task::spawn_blocking(move || VirtualDisplay::new(w, h))
            .await
            .context("virtual display task failed")??;
        let display = Arc::new(display);
        *slot = (size, Arc::downgrade(&display));
        Ok(display)
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        let id = self.id;
        self.shared.update(|list| list.retain(|m| m.0 != id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u8) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, n], 50000))
    }

    #[test]
    fn first_client_sets_the_size_and_the_next_inherits_it() {
        let shared = SharedDisplay::new();
        assert_eq!(shared.size(), None);

        let first = shared.join(peer(1));
        let second = shared.join(peer(2));
        assert_eq!(shared.size(), None, "connecting doesn't count until a size is requested");
        assert_eq!(first.request((3440, 1440)), (3440, 1440));
        assert_eq!(second.request((1920, 1080)), (3440, 1440), "later clients get the first one's size");
        assert_eq!(shared.size_setter(), Some(peer(1)));

        let mut changes = second.size_changes();
        changes.mark_unchanged();
        let third = shared.join(peer(3));
        assert_eq!(third.request_default((800, 608)), (3440, 1440));
        assert!(!changes.has_changed().unwrap(), "joining changes nothing for the others");

        drop(first);
        assert!(changes.has_changed().unwrap(), "the size setter left");
        assert_eq!(shared.size(), Some((1920, 1080)), "the next client's own request takes over");
        assert_eq!(shared.size_setter(), Some(peer(2)));

        drop(third);
        drop(second);
        assert_eq!((shared.size(), shared.size_setter()), (None, None));
    }

    #[test]
    fn default_request_keeps_an_explicit_one() {
        let shared = SharedDisplay::new();
        let only = shared.join(peer(1));
        only.request((2560, 1328));
        assert_eq!(only.request_default((1920, 1080)), (2560, 1328));
        assert_eq!(only.request((1280, 720)), (1280, 720), "the size setter may ask again");
    }

    #[test]
    fn same_size_handover_is_not_a_change() {
        let shared = SharedDisplay::new();
        let (first, second) = (shared.join(peer(1)), shared.join(peer(2)));
        first.request((1920, 1088));
        second.request((1920, 1088));
        let mut changes = second.size_changes();
        changes.mark_unchanged();
        drop(first);
        assert!(!changes.has_changed().unwrap());
    }
}
