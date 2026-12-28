//! Startup for the GTK4 board, the way every drawer starts (bar-anchor's
//! `boot`).

use crate::board::{Board, Msg};
use bar_anchor::boot;
use bar_anchor::link::{self, Link};
use gtk::glib;
use gtk::prelude::*;
use std::sync::{Arc, Mutex};
use yard_core::model::Snapshot;
use yard_core::protocol::{Event, Request, SubKind};

/// Follows the daemon on a thread, reconnecting forever. Every line is an
/// event: one the board cannot read arrives as `Event::Undecoded`, which the
/// board answers with a notice, never by dropping the link. Consecutive
/// snapshots coalesce into the latest slot so slow UI frames never back up.
fn follow(tx: async_channel::Sender<Msg>, pending_snap: Arc<Mutex<Option<Snapshot>>>) {
    let hello = serde_json::to_string(&Request::Subscribe { kind: SubKind::Board }).unwrap_or_default();
    link::follow(
        "yard-board",
        move || link::connect_unix(&yard_core::transport::endpoint(), &hello),
        |line| Some(Event::decode(line)),
        move |l| {
            let msg = match l {
                Link::Up => Msg::Connected,
                Link::Event(Event::Snapshot(s)) => {
                    let was_empty = if let Ok(mut g) = pending_snap.lock() {
                        let empty = g.is_none();
                        *g = Some(*s);
                        empty
                    } else {
                        return false;
                    };
                    if !was_empty {
                        return true;
                    }
                    Msg::SnapshotReady
                }
                Link::Event(e) => Msg::Event(e),
                Link::Down => Msg::Disconnected,
            };
            tx.send_blocking(msg).is_ok()
        },
    );
}

pub fn main() -> glib::ExitCode {
    if boot::version_flag("yard-board", env!("CARGO_PKG_VERSION")) {
        return glib::ExitCode::SUCCESS;
    }
    // The daemon decides when a board starts; a second one (a demo, a nested
    // session) must not hand itself to the first over D-Bus.
    let app = boot::application("io.github.nathanielinman.Switchyard");
    boot::on_activate_once(&app, |app| {
        let (tx, rx) = async_channel::unbounded::<Msg>();
        let pending_snap: Arc<Mutex<Option<Snapshot>>> = Arc::new(Mutex::new(None));
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one; ignore notifications while hidden so the
        // main loop stays asleep.
        let board = Board::new(app, tx.clone(), pending_snap.clone());
        let drawers = boot::join_drawers_when("switchyard", board.open_flag(), &tx, || Msg::OtherDrawerOpened);
        // Stopped while open (a logout, an upgrade), the board takes its
        // mouse binds back out of Hyprland before it goes.
        boot::on_terminate({
            let (board, app) = (board.clone(), app.clone());
            move || board.quit(&app)
        });
        follow(tx, pending_snap);
        boot::run_loop(rx, drawers, move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}
