//! Folders side by side, as in the Finder of a Mac. The open folder is one of the columns; this keeps the
//! lists of the others.

use super::files::{FileList, Sort};
use eframe::egui::Context;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use zipline::backend::{Entry, Store};

pub const WIDTH: f32 = 230.0;

pub enum Side {
    Loading(Receiver<anyhow::Result<Vec<Entry>>>),
    Ready(FileList),
    Failed(String),
}

#[derive(Default)]
pub struct Columns {
    sides: HashMap<String, Side>,
    /// What was open and selected when the columns were last scrolled into view.
    pub shown: (String, String),
}

impl Columns {
    /// The list of a folder, which is loaded if it is not there yet.
    pub fn side(&mut self, store: &Store, dir: &str, sort: (Sort, bool), hidden: bool, ctx: &Context) -> &mut Side {
        let side = self.sides.entry(dir.into()).or_insert_with(|| {
            let (tx, rx) = channel();
            let (store, dir, ctx) = (store.clone(), dir.to_string(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(store.list(&dir));
                ctx.request_repaint();
            });
            Side::Loading(rx)
        });
        if let Side::Loading(rx) = side
            && let Ok(r) = rx.try_recv()
        {
            *side = match r {
                Ok(l) => Side::Ready(FileList::new(l, sort, hidden, false)),
                Err(e) => Side::Failed(format!("{e:#}")),
            };
        }
        if let Side::Ready(l) = side
            && (l.sort != sort || l.show_hidden != hidden)
        {
            (l.sort, l.show_hidden) = (sort, hidden);
            l.arrange();
        }
        side
    }

    /// The folder that was open until now becomes one of the others.
    pub fn keep(&mut self, dir: String, list: FileList) {
        // Enough for a deep folder and everything that was looked at around it.
        if self.sides.len() > 100 {
            self.sides.clear();
        }
        self.sides.insert(dir, Side::Ready(list));
    }

    /// How far a folder was scrolled, now that it is the open one.
    pub fn take_offset(&mut self, dir: &str) -> Option<f32> {
        match self.sides.remove(dir) {
            Some(Side::Ready(l)) => Some(l.offset),
            _ => None,
        }
    }

    /// Something may have changed, or this is another computer.
    pub fn clear(&mut self) {
        self.sides.clear();
    }
}
