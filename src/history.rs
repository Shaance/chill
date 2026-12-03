use std::{
    collections::VecDeque,
    io::{self, Write},
};

use crate::storage::Storage;

const RETAINED_RESULTS: usize = 16;

#[derive(Default)]
pub struct History {
    retained: VecDeque<(u64, String)>,
}

impl History {
    pub fn newest_first(&self) -> impl Iterator<Item = &str> {
        self.retained.iter().rev().map(|(_, id)| id.as_str())
    }

    pub fn restore(&mut self, storage: &Storage, id: String, finished: u64) {
        self.retained.push_back((finished, id));
        self.retained.make_contiguous().sort_unstable();
        self.trim(storage);
    }

    pub fn remember(&mut self, storage: &Storage, id: String, finished: u64) {
        self.retained.push_back((finished, id));
        self.trim(storage);
    }

    fn trim(&mut self, storage: &Storage) {
        if self.retained.len() <= RETAINED_RESULTS {
            return;
        }
        let (_, oldest) = self
            .retained
            .pop_front()
            .expect("retention has an oldest job");
        let expire = storage.prune_output(&oldest).and_then(|()| {
            if let Some(mut record) = storage.read(&oldest)? {
                record.audit = None;
                storage.write(&oldest, &record)?;
            }
            Ok(())
        });
        if let Err(error) = expire {
            let _ = writeln!(
                io::stderr().lock(),
                "chill: could not prune job {oldest} history: {error}"
            );
        }
    }
}
