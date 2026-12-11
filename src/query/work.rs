use crate::error::{ErrorCode, err_coded};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) struct Work {
    limit: usize,
    used: AtomicUsize,
    failed: AtomicBool,
}

impl Work {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
        }
    }

    #[inline(never)]
    pub(crate) fn charge(&self) -> Result<()> {
        self.check()?;
        let used = self.used.load(Ordering::Relaxed);
        let Some(next) = used.checked_add(1).filter(|n| *n <= self.limit) else {
            self.failed.store(true, Ordering::Relaxed);
            return Err(err_coded!(ErrorCode::Qry016));
        };
        self.used.store(next, Ordering::Relaxed);
        super::engine::path_event("work_charged");
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<()> {
        super::engine::path_event("work_touched");
        if self.failed.load(Ordering::Relaxed) {
            return Err(err_coded!(ErrorCode::Qry016));
        }
        Ok(())
    }
}

#[inline]
pub(crate) fn charge(work: Option<&Work>) -> Result<()> {
    match work {
        Some(work) => work.charge(),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_counter_boundaries() {
        let work = Work::new(0);
        assert_eq!(
            crate::MinigrafError::from(work.charge().unwrap_err()).code(),
            "QRY-016"
        );
        assert_eq!(work.used.load(Ordering::Relaxed), 0);
        let work = Work::new(usize::MAX);
        work.used.store(usize::MAX - 1, Ordering::Relaxed);
        work.charge().unwrap();
        assert_eq!(work.used.load(Ordering::Relaxed), usize::MAX);
        assert_eq!(
            crate::MinigrafError::from(work.charge().unwrap_err()).code(),
            "QRY-016"
        );
        assert_eq!(work.used.load(Ordering::Relaxed), usize::MAX);
    }
}
