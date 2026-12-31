//! Generation-checked page handles for async UI callbacks.
//!
//! Mirrors the safety model of Slint's `Weak` component handle in `#![no_std]` code without
//! heap allocation or reference counting: background work carries only a [`PageHandle`]
//! `(slot, generation)` pair, and results are validated on the UI task before mutating any page.

use core::marker::PhantomData;

/// Lightweight, `Copy` handle identifying a single page instance.
///
/// Safe to send across tasks or interrupts: it grants no direct access to page state or draw
/// objects. Mutating a page requires presenting the handle to [`PageTable`] on the UI task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PageHandle {
    slot: u16,
    generation: u32,
}

impl PageHandle {
    /// Returns the slot index in the [`PageTable`].
    #[inline]
    pub const fn slot(self) -> u16 {
        self.slot
    }

    /// Returns the non-zero generation counter of this page instance.
    #[inline]
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

/// Token for a single in-flight async request bound to a specific [`PageHandle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PageRequest {
    handle: PageHandle,
    request_id: u32,
}

impl PageRequest {
    /// Returns the target page handle.
    #[inline]
    pub const fn handle(self) -> PageHandle {
        self.handle
    }

    /// Returns the non-zero request identifier.
    #[inline]
    pub const fn request_id(self) -> u32 {
        self.request_id
    }
}

/// Error returned when an async receipt cannot be applied to a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PageReceiptError {
    /// The handle's slot index is out of bounds for this table.
    InvalidSlot,
    /// The page has been closed or the slot has been reused with a newer generation.
    Stale,
    /// This request token has already been completed.
    AlreadyCompleted,
    /// No pending request slot is available on this page.
    NoPendingRequest,
}

/// UI-thread-only reference to a live page's state.
///
/// Deliberately `!Send` and `!Sync` so host callers cannot pass a live drawing object across
/// threads; only [`PageHandle`] / [`PageRequest`] may cross thread boundaries.
pub struct PageRef<'a, T> {
    value: &'a mut T,
    _not_send_sync: PhantomData<*mut ()>,
}

impl<'a, T> PageRef<'a, T> {
    /// Borrows the underlying page state immutably.
    #[inline]
    pub fn get(&self) -> &T {
        self.value
    }

    /// Borrows the underlying page state mutably.
    #[inline]
    pub fn get_mut(&mut self) -> &mut T {
        self.value
    }
}

struct PageSlot<T> {
    generation: u32,
    next_request_id: u32,
    pending_request: Option<u32>,
    value: Option<T>,
}

impl<T> PageSlot<T> {
    const fn empty() -> Self {
        Self {
            generation: 1,
            next_request_id: 1,
            pending_request: None,
            value: None,
        }
    }
}

/// Fixed-capacity, allocation-free table mapping [`PageHandle`] values to live page state.
pub struct PageTable<T, const N: usize> {
    slots: [PageSlot<T>; N],
}

#[inline]
const fn next_nonzero_u32(current: u32) -> u32 {
    let next = current.wrapping_add(1);
    if next == 0 { 1 } else { next }
}

impl<T, const N: usize> Default for PageTable<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> PageTable<T, N> {
    /// Creates an empty page table with all slots available.
    pub const fn new() -> Self {
        Self {
            slots: [const { PageSlot::empty() }; N],
        }
    }

    /// Opens a new page in the first free slot and returns its [`PageHandle`].
    ///
    /// Returns `None` if all `N` slots are currently occupied.
    pub fn open(&mut self, value: T) -> Option<PageHandle> {
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.value.is_none() {
                slot.value = Some(value);
                slot.pending_request = None;
                return Some(PageHandle {
                    slot: idx as u16,
                    generation: slot.generation,
                });
            }
        }
        None
    }

    /// Closes the page referenced by `handle`, releasing its state immediately.
    ///
    /// Advances the slot's generation (wrapping `u32::MAX` -> `1`, never `0`) so any outstanding
    /// handles or request tokens for the closed page are permanently invalidated.
    pub fn close(&mut self, handle: PageHandle) -> Option<T> {
        let slot = self.slots.get_mut(handle.slot as usize)?;
        if slot.value.is_none() || slot.generation != handle.generation {
            return None;
        }
        slot.pending_request = None;
        slot.generation = next_nonzero_u32(slot.generation);
        slot.value.take()
    }

    /// Returns `true` if `handle` still refers to a live page.
    #[inline]
    pub fn is_live(&self, handle: PageHandle) -> bool {
        self.slots
            .get(handle.slot as usize)
            .is_some_and(|slot| slot.value.is_some() && slot.generation == handle.generation)
    }

    /// Upgrades a [`PageHandle`] into a UI-thread-only mutable reference, similar to
    /// `slint::Weak::upgrade`.
    pub fn upgrade(&mut self, handle: PageHandle) -> Option<PageRef<'_, T>> {
        let slot = self.slots.get_mut(handle.slot as usize)?;
        if slot.generation != handle.generation {
            return None;
        }
        let value = slot.value.as_mut()?;
        Some(PageRef {
            value,
            _not_send_sync: PhantomData,
        })
    }

    /// Starts a tracked async request for `handle`.
    ///
    /// Returns `Err` if the handle is invalid, stale, or already has a pending request.
    pub fn begin_request(&mut self, handle: PageHandle) -> Result<PageRequest, PageReceiptError> {
        let slot = self
            .slots
            .get_mut(handle.slot as usize)
            .ok_or(PageReceiptError::InvalidSlot)?;
        if slot.value.is_none() || slot.generation != handle.generation {
            return Err(PageReceiptError::Stale);
        }
        if slot.pending_request.is_some() {
            return Err(PageReceiptError::NoPendingRequest);
        }
        let request_id = slot.next_request_id;
        slot.next_request_id = next_nonzero_u32(request_id);
        slot.pending_request = Some(request_id);
        Ok(PageRequest { handle, request_id })
    }

    /// Validates `handle` on the UI task and runs `f` if the page is still live.
    pub fn apply_receipt<F, R>(
        &mut self,
        handle: PageHandle,
        f: F,
    ) -> Result<R, PageReceiptError>
    where
        F: FnOnce(&mut T) -> R,
    {
        let slot = self
            .slots
            .get_mut(handle.slot as usize)
            .ok_or(PageReceiptError::InvalidSlot)?;
        if slot.generation != handle.generation {
            return Err(PageReceiptError::Stale);
        }
        let value = slot.value.as_mut().ok_or(PageReceiptError::Stale)?;
        Ok(f(value))
    }

    /// Completes a tracked [`PageRequest`] at most once.
    ///
    /// Rejects stale handles (closed or reused page) and duplicate completions of the same
    /// request token.
    pub fn complete_request<F, R>(
        &mut self,
        request: PageRequest,
        f: F,
    ) -> Result<R, PageReceiptError>
    where
        F: FnOnce(&mut T) -> R,
    {
        let slot = self
            .slots
            .get_mut(request.handle.slot as usize)
            .ok_or(PageReceiptError::InvalidSlot)?;
        if slot.value.is_none() || slot.generation != request.handle.generation {
            return Err(PageReceiptError::Stale);
        }
        match slot.pending_request {
            Some(active_id) if active_id == request.request_id => {
                slot.pending_request = None;
                let value = slot.value.as_mut().ok_or(PageReceiptError::Stale)?;
                Ok(f(value))
            }
            _ => Err(PageReceiptError::AlreadyCompleted),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicUsize, Ordering};

    struct DropCounter<'a> {
        drops: &'a AtomicUsize,
        label: u32,
    }

    impl Drop for DropCounter<'_> {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn reopen_same_slot_rejects_stale_receipt() {
        let mut table: PageTable<u32, 2> = PageTable::new();
        let first = table.open(10).unwrap();
        let old_req = table.begin_request(first).unwrap();

        assert_eq!(table.close(first), Some(10));
        assert!(!table.is_live(first));
        assert!(table.upgrade(first).is_none());

        let second = table.open(20).unwrap();
        assert_eq!(second.slot(), first.slot());
        assert_ne!(second.generation(), first.generation());

        // Old receipt must not pollute the newly opened page in the same slot.
        assert_eq!(
            table.apply_receipt(first, |v| *v = 999),
            Err(PageReceiptError::Stale)
        );
        assert_eq!(
            table.complete_request(old_req, |v| *v = 888),
            Err(PageReceiptError::Stale)
        );
        assert_eq!(*table.upgrade(second).unwrap().get(), 20);
    }

    #[test]
    fn close_releases_page_resources() {
        let drops = AtomicUsize::new(0);
        let mut table: PageTable<DropCounter<'_>, 1> = PageTable::new();
        let handle = table
            .open(DropCounter {
                drops: &drops,
                label: 1,
            })
            .unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        let closed = table.close(handle).unwrap();
        assert_eq!(closed.label, 1);
        drop(closed);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // Closing again returns None.
        assert!(table.close(handle).is_none());
    }

    #[test]
    fn generation_wraps_skipping_zero() {
        let mut table: PageTable<u8, 1> = PageTable::new();
        table.slots[0].generation = u32::MAX;

        let h1 = table.open(1).unwrap();
        assert_eq!(h1.generation(), u32::MAX);
        assert_eq!(table.close(h1), Some(1));

        let h2 = table.open(2).unwrap();
        assert_eq!(h2.generation(), 1);
        assert_ne!(h2.generation(), 0);
        assert_eq!(
            table.apply_receipt(h1, |v| *v = 99),
            Err(PageReceiptError::Stale)
        );
        assert_eq!(*table.upgrade(h2).unwrap().get(), 2);
    }

    #[test]
    fn duplicate_completion_is_rejected() {
        let mut table: PageTable<u32, 1> = PageTable::new();
        let handle = table.open(0).unwrap();
        let req = table.begin_request(handle).unwrap();

        assert_eq!(table.complete_request(req, |v| *v += 1), Ok(()));
        assert_eq!(
            table.complete_request(req, |v| *v += 1),
            Err(PageReceiptError::AlreadyCompleted)
        );
        assert_eq!(*table.upgrade(handle).unwrap().get(), 1);
    }

    #[test]
    fn invalid_slot_is_rejected() {
        let mut table: PageTable<u32, 1> = PageTable::new();
        let bogus = PageHandle {
            slot: 9,
            generation: 1,
        };
        assert!(!table.is_live(bogus));
        assert!(table.upgrade(bogus).is_none());
        assert_eq!(
            table.begin_request(bogus),
            Err(PageReceiptError::InvalidSlot)
        );
        assert_eq!(
            table.apply_receipt(bogus, |v| *v = 1),
            Err(PageReceiptError::InvalidSlot)
        );
    }
}
