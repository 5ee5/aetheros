//! Cross-CPU TLB shootdown. Single-CPU until SMP bring-up (stage 6).

use crate::mem::addr::Page;

pub fn shootdown(_page: Page) {}
