//! [`TableRows`]: the map of [`MvStore::rows`](super::MvStore::rows), from the row id of a
//! table row to its version chain, on concurrent B+-trees ([`bbtree::BBTreeMap`]).
//!
//! Each table has its own B+-tree, keyed by the integer row id, and a directory maps the
//! table id to the tree. A table row always has an integer row id ([`RowKey::Int`]),
//! because the store does not support WITHOUT ROWID tables.
//!
//! One tree for all tables, keyed by the table id and the row id together, is slower. A
//! B+-tree node compares the search key with 2 bytes of each key, after the bytes that
//! all keys below the node share. The root and the nodes on the edges of the tree take
//! the bytes that all keys of the tree share. With more than one table, the 2 bytes
//! after those are the last byte of the table id and the first byte of the row id, which
//! are the same for nearly all rows of a table. Then each search in those nodes must
//! read the full keys, in the leaves. In a tree of one table, the 2 bytes are bytes of
//! the row ids that are different.
//!
//! [`TableRows::free_empty_trees`] frees each tree that holds no entry, so that a table
//! that is dropped, or that has no rows left, keeps no memory. A lookup holds no count on
//! the tree that it reads, so that call runs only while no other thread uses the map. An
//! entry refers to no tree, and a walk ([`RowRange`]) holds a count on the tree that it
//! walks, so a cursor can keep them while a checkpoint frees trees.
//!
//! The B+-tree gives out no references into its nodes. So a lookup and an iterator give
//! out a [`RowEntry`], which holds a clone of the key and of the `Arc` of the chain. A
//! writer that locks a chain must check [`RowEntry::is_removed`] after it gets the lock,
//! as with the skip list that the map replaces: the flag is in the chain
//! ([`VersionSlot`]), and [`RowEntry::remove`] sets it when it takes the chain out of
//! the map.
//!
//! No closure that the map runs while it holds a leaf latch waits for another lock. GC
//! locks a chain and then removes it from the map, so a closure that waited for a chain
//! under a leaf latch could deadlock with GC. [`TableRows::for_each_chain_mut`] only tries
//! the lock of a chain under a leaf latch.

use std::ops::{Bound, ControlFlow, Deref, RangeBounds, RangeInclusive};
use std::ptr::NonNull;

use crate::alloc::{ConcurrentAllocator, Layout, TryReserveError};
use crate::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use crate::sync::Arc;
use crate::sync::{RwLock, RwLockWriteGuard};

use super::{MVTableId, RowID, RowKey, RowVersionChain, RowVersions};

/// The version chain of a row in a lock, and whether GC took the chain out of the map
/// that held it. [`super::RowVersions`] is an `Arc` of it. It dereferences to the lock,
/// so `versions.read()` and `versions.write()` lock the chain.
pub struct VersionSlot<C> {
    chain: RwLock<C>,
    /// Set when the chain was removed from [`TableRows`], after the removal. A remover
    /// that holds the write lock of the chain sets it before it lets the lock go, so a
    /// writer that gets the lock after that sees it.
    unlinked: AtomicBool,
}

impl<C> VersionSlot<C> {
    pub fn new(chain: C) -> Self {
        Self {
            chain: RwLock::new(chain),
            unlinked: AtomicBool::new(false),
        }
    }

    /// Whether the chain was removed from the map that held it.
    fn is_unlinked(&self) -> bool {
        self.unlinked.load(Ordering::Acquire)
    }

    fn mark_unlinked(&self) {
        self.unlinked.store(true, Ordering::Release);
    }
}

impl<C> Deref for VersionSlot<C> {
    type Target = RwLock<C>;

    fn deref(&self) -> &RwLock<C> {
        &self.chain
    }
}

impl<C: std::fmt::Debug> std::fmt::Debug for VersionSlot<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VersionSlot")
            .field("chain", &self.chain)
            .field("unlinked", &self.is_unlinked())
            .finish()
    }
}

/// Gives the pages of the B+-trees from a Turso allocator.
#[derive(Clone)]
struct PageAllocator<A>(A);

// SAFETY: every method forwards to `A`, whose `Allocator` contract gives the same
// guarantees: the pages are valid, zeroed where asked, and taken back by any clone. A
// `ConcurrentAllocator` does not unwind, and a clone of it is the same allocator.
unsafe impl<A: ConcurrentAllocator> bbtree::Allocator for PageAllocator<A> {
    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<u8>, bbtree::AllocError> {
        self.0
            .allocate_zeroed(layout)
            .map(|block| block.cast::<u8>())
            .map_err(|_| bbtree::AllocError)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: the caller gives back a block that `allocate_zeroed` handed out for
        // `layout`, from `self.0` or a clone of it.
        unsafe { self.0.deallocate(ptr, layout) }
    }
}

/// The rows of one table, keyed by row id.
type RowTree<A> = bbtree::BBTreeMap<i64, RowVersions<A>, bbtree::Auto, PageAllocator<A>>;

/// The tree of a table in the directory, and the walks that hold it.
struct TableTree<A: ConcurrentAllocator> {
    rows: RowTree<A>,
    /// The number of walks ([`TableWalk`]) over the tree. [`TableRows::free_empty_trees`]
    /// keeps a tree that a walk holds.
    walks: AtomicUsize,
}

/// A tree of the directory. The [`TableRows`] that holds it in its directory owns it,
/// and frees it in [`TableRows::free_empty_trees`] or when it is dropped.
struct TreeRef<A: ConcurrentAllocator>(NonNull<TableTree<A>>);

impl<A: ConcurrentAllocator> Clone for TreeRef<A> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<A: ConcurrentAllocator> Copy for TreeRef<A> {}

// SAFETY: a `TreeRef` is a shared reference to a tree. The thread that frees the tree
// owns the map, or no other thread uses the map then (`TableRows::free_empty_trees`).
// So it can go to other threads when the tree can be shared and sent.
unsafe impl<A: ConcurrentAllocator> Send for TreeRef<A> where RowTree<A>: Send + Sync {}
// SAFETY: as for `Send`: a shared `TreeRef` gives only shared references to the tree.
unsafe impl<A: ConcurrentAllocator> Sync for TreeRef<A> where RowTree<A>: Send + Sync {}

type Directory<A> = bbtree::BBTreeMap<i64, TreeRef<A>, bbtree::Auto, PageAllocator<A>>;

/// The row id of `id`. Only table rows go into the map, and they have integer row ids.
#[inline]
fn row_of(id: &RowID) -> i64 {
    match id.row_id {
        RowKey::Int(row_id) => row_id,
        RowKey::Record(_) => panic!("a table row has an integer row id: {id:?}"),
    }
}

/// How many entries a walk of [`TableRows::for_each_chain_mut`] keeps for after its scan,
/// at most. The scan stops there, and the walk handles them before it scans on.
const VISIT_BATCH: usize = 64;

/// The map from the row id of a table row to its version chain. See the module
/// documentation.
pub struct TableRows<A: ConcurrentAllocator> {
    /// The tree of each table that has had a row in the map since
    /// [`Self::free_empty_trees`] last ran.
    tables: Directory<A>,
    alloc: A,
}

/// Where a walk of [`TableRows::for_each_chain_mut`] stopped.
pub(super) struct ChainWalk {
    /// The number of entries that the walk visited.
    pub(super) visited: usize,
    /// The row id of the last entry that the walk visited.
    pub(super) last: Option<RowID>,
}

impl<A: ConcurrentAllocator> TableRows<A> {
    pub fn new_in(alloc: A) -> Self {
        Self {
            tables: bbtree::BBTreeMap::new_in(PageAllocator(alloc.clone())),
            alloc,
        }
    }

    /// The tree of `table_id`, if the table has one.
    #[inline]
    fn table(&self, table_id: MVTableId) -> Option<&TableTree<A>> {
        let tree = self.tables.get_copied(&table_id.0)?;
        // SAFETY: the directory holds the tree. Only `free_empty_trees` frees a tree that
        // the map holds, while no other thread uses the map, and the callers of this
        // function keep the reference only while they use the map or hold a walk count.
        Some(unsafe { tree.0.as_ref() })
    }

    /// The tree of `table_id`, after it adds one if the table has none.
    fn table_or_insert(&self, table_id: MVTableId) -> Result<&TableTree<A>, TryReserveError> {
        if let Some(tree) = self.table(table_id) {
            return Ok(tree);
        }
        let fresh = NonNull::from(Box::leak(Box::new(TableTree {
            rows: RowTree::new_in(PageAllocator(self.alloc.clone())),
            walks: AtomicUsize::new(0),
        })));
        let held = self
            .tables
            .get_or_insert(table_id.0, TreeRef(fresh), |_, held| *held);
        if !matches!(&held, Ok(held) if held.0 == fresh) {
            // Another thread added a tree first, or the directory has no room.
            // SAFETY: `fresh` came from `Box::leak` above, and the directory does not
            // hold it.
            drop(unsafe { Box::from_raw(fresh.as_ptr()) });
        }
        let held = held.map_err(|_| TryReserveError)?;
        // SAFETY: as in `table`.
        Ok(unsafe { held.0.as_ref() })
    }

    /// The entry of `id`, if the map holds one.
    #[inline]
    pub fn get(&self, id: &RowID) -> Option<RowEntry<'_, A>> {
        let value = self.table(id.table_id)?.rows.get_cloned(&row_of(id))?;
        Some(RowEntry {
            map: self,
            key: id.clone(),
            value,
        })
    }

    /// The entry of `id`, after it inserts the chain that `make` returns if the map holds
    /// none.
    pub fn try_get_or_insert_with(
        &self,
        id: RowID,
        make: impl FnOnce() -> RowVersions<A>,
    ) -> Result<RowEntry<'_, A>, TryReserveError> {
        let tree = &self.table_or_insert(id.table_id)?.rows;
        // One descent: the insert takes the chain before it knows whether the row has one.
        // A chain that holds no version costs one small allocation, less than a second
        // descent for each new row.
        let value = tree
            .get_or_insert(row_of(&id), make(), |_, value| value.clone())
            .map_err(|_| TryReserveError)?;
        Ok(RowEntry {
            map: self,
            key: id,
            value,
        })
    }

    /// Inserts `value` as the chain of `id`, and returns the chain it replaces.
    pub fn insert(&self, id: RowID, value: RowVersions<A>) -> Option<RowVersions<A>> {
        let old = self
            .table_or_insert(id.table_id)
            .ok()
            .and_then(|tree| tree.rows.insert(row_of(&id), value).ok())
            .unwrap_or_else(|| panic!("{}", crate::alloc::ALLOC_ERR_MSG));
        if let Some(old) = &old {
            old.mark_unlinked();
        }
        old
    }

    /// Removes the entry of `id`, and returns it.
    pub fn remove(&self, id: &RowID) -> Option<RowEntry<'_, A>> {
        let (_, value) = self.table(id.table_id)?.rows.remove_entry(&row_of(id))?;
        value.mark_unlinked();
        Some(RowEntry {
            map: self,
            key: id.clone(),
            value,
        })
    }

    /// Removes all the entries of the table `table_id`. An entry that another thread
    /// inserts meanwhile may stay.
    pub(super) fn remove_table(&self, table_id: MVTableId) {
        let Some(tree) = self.table(table_id) else {
            return;
        };
        // A walk that removes the entry it is at must look for the next one again. So
        // the scan takes a batch of row ids first, and the removals follow it.
        let mut batch = Vec::with_capacity(VISIT_BATCH);
        let mut from = Bound::Unbounded;
        loop {
            tree.rows
                .scan::<i64, ()>((from, Bound::Unbounded), |row_id, _| {
                    batch.push(*row_id);
                    if batch.len() == VISIT_BATCH {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
            let Some(&last) = batch.last() else {
                return;
            };
            for row_id in batch.drain(..) {
                if let Some(chain) = tree.rows.remove(&row_id) {
                    chain.mark_unlinked();
                }
            }
            if last == i64::MAX {
                return;
            }
            from = Bound::Excluded(last);
        }
    }

    /// The entries whose row ids lie in `range`, in order, and in reverse from the back.
    /// The iterator holds no latch between its steps: an entry that another thread
    /// inserts or removes meanwhile may or may not show, and an entry present for the
    /// whole walk shows once.
    pub fn range(&self, range: impl RangeBounds<RowID>) -> RowRange<'_, A> {
        let bounds = range_bounds(&range);
        RowRange {
            map: self,
            start: bounds.map_or((0, 0), |(start, _)| start),
            end: bounds.map_or((0, 0), |(_, end)| end),
            pending: bounds.map(|(start, end)| (start.0, end.0)),
            front: None,
            back: None,
        }
    }

    /// All the entries, in order.
    pub fn iter(&self) -> RowRange<'_, A> {
        self.range(..)
    }

    /// Runs `visit` on the chain of each entry whose row id lies in `range`, in order,
    /// with the chain locked for writes, until it has visited `limit` entries. Skips the
    /// tables for which `skip_table` returns true. If `remove_empty`, removes each entry
    /// whose chain is empty after the visit, if the chain is still empty when the walk
    /// removes it. As with [`Self::range`], an entry that another thread inserts or
    /// removes meanwhile may or may not be visited.
    ///
    /// GC walks the map with this function. An iterator clones the `Arc` of each chain,
    /// and it looks for its next entry again after each removal in the leaf it is in.
    /// This walk visits a chain while the scan of the tree holds the leaf of the entry
    /// latched shared, so it clones only the chains that it must handle after the
    /// scan. So `visit` must not wait for a lock or use the map, and writers of the leaf
    /// wait while it runs. A chain that another thread holds, and an entry to remove,
    /// the walk handles after the scan lets go of the leaf.
    pub(super) fn for_each_chain_mut(
        &self,
        range: impl RangeBounds<RowID>,
        limit: usize,
        remove_empty: bool,
        mut skip_table: impl FnMut(MVTableId) -> bool,
        mut visit: impl FnMut(&mut RowVersionChain<A>),
    ) -> ChainWalk {
        let mut walk = ChainWalk {
            visited: 0,
            last: None,
        };
        let Some((start, end)) = range_bounds(&range) else {
            return walk;
        };
        // The chains to handle after the scan, with whether the scan visited them.
        let mut later: Vec<(i64, RowVersions<A>, bool)> = Vec::with_capacity(VISIT_BATCH);
        let mut next_table = Some(start.0);
        while let Some(low) = next_table {
            if walk.visited == limit {
                break;
            }
            let Some((table_id, tree)) = self.tables.first_copied(low..=end.0) else {
                break;
            };
            next_table = table_id.checked_add(1).filter(|next| *next <= end.0);
            let table = MVTableId(table_id);
            let first = if table_id == start.0 {
                start.1
            } else {
                i64::MIN
            };
            let last = if table_id == end.0 { end.1 } else { i64::MAX };
            if first > last || skip_table(table) {
                continue;
            }
            // SAFETY: as in `table`.
            let tree = unsafe { &tree.0.as_ref().rows };
            let mut from = Bound::Included(first);
            loop {
                let mut scanned = None;
                let stopped = tree.scan((from, Bound::Included(last)), |row_id, chain| {
                    scanned = Some(*row_id);
                    walk.visited += 1;
                    match try_write_in_scan(chain) {
                        Some(mut versions) => {
                            visit(&mut versions);
                            if remove_empty && versions.is_empty() {
                                later.push((*row_id, chain.clone(), true));
                            }
                        }
                        None => later.push((*row_id, chain.clone(), false)),
                    }
                    if walk.visited == limit || later.len() == VISIT_BATCH {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
                for (row_id, chain, visited) in later.drain(..) {
                    let mut versions = chain.write();
                    if chain.is_unlinked() {
                        continue;
                    }
                    if !visited {
                        visit(&mut versions);
                    }
                    // GC removes a chain only while it holds the write lock of the chain,
                    // and the flag tells a writer that gets the lock after that to retry.
                    if remove_empty
                        && versions.is_empty()
                        && tree
                            .remove_if(&row_id, |_, held| Arc::ptr_eq(held, &chain))
                            .is_some()
                    {
                        chain.mark_unlinked();
                    }
                }
                let Some(row_id) = scanned else {
                    break;
                };
                walk.last = Some(RowID::new(table, RowKey::Int(row_id)));
                if stopped.is_none() || walk.visited == limit || row_id == last {
                    break;
                }
                from = Bound::Excluded(row_id);
            }
        }
        walk
    }

    /// The trees of all the tables, in the order of their table ids.
    fn trees(&self) -> Vec<(i64, TreeRef<A>)> {
        let mut trees = Vec::new();
        self.tables.scan::<i64, ()>(.., |table_id, tree| {
            trees.push((*table_id, *tree));
            ControlFlow::Continue(())
        });
        trees
    }

    /// Whether the map holds no entry, at some moment during the call for each table.
    pub fn is_empty(&self) -> bool {
        self.trees().into_iter().all(|(_, tree)| {
            // SAFETY: as in `table`.
            unsafe { tree.0.as_ref() }.rows.is_empty()
        })
    }

    /// The number of entries. Walks the whole map: not for hot paths.
    pub fn len(&self) -> usize {
        let mut len = 0;
        for (_, tree) in self.trees() {
            // SAFETY: as in `table`.
            let tree = unsafe { tree.0.as_ref() };
            tree.rows.scan::<i64, ()>(.., |_, _| {
                len += 1;
                ControlFlow::Continue(())
            });
        }
        len
    }

    /// Removes all the entries.
    pub fn clear(&self) {
        for (table_id, _) in self.trees() {
            self.remove_table(MVTableId(table_id));
        }
    }

    /// Frees each tree that holds no entry and that no walk holds, after it removes the
    /// tree from the directory. An insert into its table later makes a new tree. Returns
    /// the number of trees that it freed.
    ///
    /// An empty tree keeps its pages until it is freed: a tree keeps the pages that its
    /// removals free, because a lookup that reads a node without a latch may still read
    /// them. So without this function, each table that ever had a row keeps memory.
    ///
    /// # Safety
    ///
    /// No other thread may use the map during the call. An entry or a walk that another
    /// thread keeps meanwhile is not a use: an entry refers to no tree, and a walk holds
    /// a count on its tree.
    pub(super) unsafe fn free_empty_trees(&self) -> usize {
        let mut freed = 0;
        for (table_id, tree) in self.trees() {
            // SAFETY: as in `table`.
            let held = unsafe { tree.0.as_ref() };
            if held.walks.load(Ordering::Acquire) != 0 || !held.rows.is_empty() {
                continue;
            }
            let removed = self.tables.remove(&table_id);
            assert!(
                removed.is_some_and(|removed| removed.0 == tree.0),
                "no other thread changes the directory while free_empty_trees runs"
            );
            // SAFETY: the tree came from `Box::leak` in `table_or_insert`, and the
            // directory held it once. No walk holds it, and no other thread uses the map
            // (the caller's contract), so nothing refers to it.
            drop(unsafe { Box::from_raw(tree.0.as_ptr()) });
            freed += 1;
        }
        freed
    }

    /// The number of trees in the directory.
    #[cfg(any(test, feature = "test_helper"))]
    pub(super) fn tree_count(&self) -> usize {
        self.trees().len()
    }
}

impl<A: ConcurrentAllocator> Drop for TableRows<A> {
    fn drop(&mut self) {
        for (_, tree) in self.trees() {
            // SAFETY: each tree came from `Box::leak` in `table_or_insert`, and the
            // directory holds it once. Nothing uses it after the map is dropped.
            drop(unsafe { Box::from_raw(tree.0.as_ptr()) });
        }
    }
}

impl<A: ConcurrentAllocator> std::fmt::Debug for TableRows<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.iter().map(|entry| (entry.key, entry.value)))
            .finish()
    }
}

/// The write lock of `chain`, if no thread holds the chain, for a scan that holds the
/// leaf of its entry. It does not wait: a thread that holds the chain may wait for the
/// leaf, as GC does when it removes an entry.
#[inline]
fn try_write_in_scan<C>(chain: &VersionSlot<C>) -> Option<RwLockWriteGuard<'_, C>> {
    // Under Shuttle, a lock is a point where the scheduler can run another thread. A
    // thread that then waits for the latch of the leaf spins without a return to the
    // scheduler, so the thread that holds the latch never runs again. So the scan takes
    // no lock, and the walk visits each chain after the scan.
    #[cfg(shuttle)]
    {
        let _ = chain;
        None
    }
    #[cfg(not(shuttle))]
    chain.try_write()
}

/// The first and the last table and row id of `range`, or `None` if no row id lies in
/// it.
fn range_bounds(range: &impl RangeBounds<RowID>) -> Option<((i64, i64), (i64, i64))> {
    match (
        range_start(range.start_bound()),
        range_end(range.end_bound()),
    ) {
        (Some(start), Some(end)) if start.0 <= end.0 => Some((start, end)),
        _ => None,
    }
}

/// The first table and the first row id in it that a range starting at `bound` holds,
/// or `None` if no row id is at or after `bound`. A record key orders after all the
/// integer keys of its table and before the next table.
fn range_start(bound: Bound<&RowID>) -> Option<(i64, i64)> {
    let next_table = |id: &RowID| Some((id.table_id.0.checked_add(1)?, i64::MIN));
    match bound {
        Bound::Unbounded => Some((i64::MIN, i64::MIN)),
        Bound::Included(id) => match id.row_id {
            RowKey::Int(row_id) => Some((id.table_id.0, row_id)),
            RowKey::Record(_) => next_table(id),
        },
        Bound::Excluded(id) => match id.row_id {
            RowKey::Int(i64::MAX) | RowKey::Record(_) => next_table(id),
            RowKey::Int(row_id) => Some((id.table_id.0, row_id + 1)),
        },
    }
}

/// The last table and the last row id in it that a range ending at `bound` holds, or
/// `None` if no row id is at or before `bound`.
fn range_end(bound: Bound<&RowID>) -> Option<(i64, i64)> {
    match bound {
        Bound::Unbounded => Some((i64::MAX, i64::MAX)),
        Bound::Included(id) => Some((id.table_id.0, row_of_end(id))),
        Bound::Excluded(id) => match id.row_id {
            RowKey::Int(i64::MIN) => Some((id.table_id.0.checked_sub(1)?, i64::MAX)),
            RowKey::Int(row_id) => Some((id.table_id.0, row_id - 1)),
            RowKey::Record(_) => Some((id.table_id.0, i64::MAX)),
        },
    }
}

/// The last row id that a range ending at `id`, included, holds in the table of `id`.
fn row_of_end(id: &RowID) -> i64 {
    match id.row_id {
        RowKey::Int(row_id) => row_id,
        RowKey::Record(_) => i64::MAX,
    }
}

/// An entry of [`TableRows`]: the row id and a clone of the `Arc` of its chain.
pub struct RowEntry<'a, A: ConcurrentAllocator> {
    /// The map that held the entry. The entry refers to no tree, so that a cursor can
    /// keep it while [`TableRows::free_empty_trees`] frees trees.
    map: &'a TableRows<A>,
    key: RowID,
    value: RowVersions<A>,
}

impl<'a, A: ConcurrentAllocator> RowEntry<'a, A> {
    #[inline]
    pub fn key(&self) -> &RowID {
        &self.key
    }

    #[inline]
    pub fn value(&self) -> &RowVersions<A> {
        &self.value
    }

    /// Whether the chain of the entry was removed from the map. A writer that locks the
    /// chain checks it after it gets the lock: GC removes a chain only while it holds the
    /// write lock of the chain.
    #[inline]
    pub(super) fn is_removed(&self) -> bool {
        self.value.is_unlinked()
    }

    /// Removes the entry from the map if the map still holds this chain for its row id.
    /// Returns whether it did.
    pub fn remove(&self) -> bool {
        let removed = self.map.table(self.key.table_id).is_some_and(|tree| {
            tree.rows
                .remove_if(&row_of(&self.key), |_, held| Arc::ptr_eq(held, &self.value))
                .is_some()
        });
        if removed {
            self.value.mark_unlinked();
        }
        removed
    }
}

type RowsOfTable<'a, A> = bbtree::bbtree_map::RangeCloned<
    'a,
    i64,
    RowVersions<A>,
    bbtree::Auto,
    PageAllocator<A>,
    i64,
    RangeInclusive<i64>,
>;

/// A walk over the rows of one table.
struct TableWalk<'a, A: ConcurrentAllocator> {
    table_id: MVTableId,
    /// Before `_hold`, so that it drops first: the tree must stay while the iterator
    /// drops.
    rows: RowsOfTable<'a, A>,
    _hold: WalkHold<'a, A>,
}

impl<'a, A: ConcurrentAllocator> TableWalk<'a, A> {
    #[inline]
    fn entry(
        &self,
        map: &'a TableRows<A>,
        (row_id, value): (i64, RowVersions<A>),
    ) -> RowEntry<'a, A> {
        RowEntry {
            map,
            key: RowID::new(self.table_id, RowKey::Int(row_id)),
            value,
        }
    }
}

/// A count of a walk on a tree, which keeps the tree while the walk lives.
struct WalkHold<'a, A: ConcurrentAllocator>(&'a TableTree<A>);

impl<'a, A: ConcurrentAllocator> WalkHold<'a, A> {
    fn new(tree: &'a TableTree<A>) -> Self {
        // `free_empty_trees` runs while no other thread uses the map, so it cannot run
        // between the lookup of the tree and this count.
        tree.walks.fetch_add(1, Ordering::Relaxed);
        Self(tree)
    }
}

impl<A: ConcurrentAllocator> Drop for WalkHold<'_, A> {
    fn drop(&mut self) {
        // Release: a `free_empty_trees` that reads a count of zero sees the iterator
        // dropped.
        self.0.walks.fetch_sub(1, Ordering::Release);
    }
}

/// The iterator of [`TableRows::range`]. It walks one table at a time from each end.
/// When no table is left between the ends, both ends walk the same table, with one
/// iterator of the tree.
pub struct RowRange<'a, A: ConcurrentAllocator> {
    map: &'a TableRows<A>,
    /// The first table of the range and the first row id in it.
    start: (i64, i64),
    /// The last table of the range and the last row id in it.
    end: (i64, i64),
    /// The first and the last table id, both included, of the tables that neither end
    /// has walked yet. `None` if no table is left.
    pending: Option<(i64, i64)>,
    front: Option<TableWalk<'a, A>>,
    back: Option<TableWalk<'a, A>>,
}

impl<'a, A: ConcurrentAllocator> RowRange<'a, A> {
    /// The same iterator, with the lifetime of the map extended to `'static`.
    ///
    /// # Safety
    ///
    /// The map must outlive the returned iterator and the entries that it gives. An
    /// `MvStore` keeps its map until it is dropped, so this holds when the caller holds
    /// an `Arc` of the store for as long as it keeps the iterator and the entries.
    pub(in crate::mvcc) unsafe fn extend_lifetime(self) -> RowRange<'static, A> {
        // SAFETY: the two types differ only in the lifetime. The caller keeps the map.
        unsafe { std::mem::transmute::<RowRange<'a, A>, RowRange<'static, A>>(self) }
    }

    /// The entry of a range that holds one row id, as the first step from either end.
    /// A lookup costs less than a walk, and a rowid seek that finds the row or not makes
    /// such a range.
    fn take_only_row(&mut self) -> Option<RowEntry<'a, A>> {
        self.pending.take()?;
        let (table_id, row_id) = self.start;
        let value = self
            .map
            .table(MVTableId(table_id))?
            .rows
            .get_cloned(&row_id)?;
        Some(RowEntry {
            map: self.map,
            key: RowID::new(MVTableId(table_id), RowKey::Int(row_id)),
            value,
        })
    }

    /// A walk over the next table from the front, or from the back if `from_back`, that
    /// has rows in the range. `None` if no table is left between the ends.
    fn walk_next_table(&mut self, from_back: bool) -> Option<TableWalk<'a, A>> {
        loop {
            let (low, high) = self.pending?;
            let found = if from_back {
                // The last table of a range is usually a table that has a tree.
                match self.map.tables.get_copied(&high) {
                    Some(tree) => Some((high, tree)),
                    None => self.map.tables.range_cloned(low..=high).next_back(),
                }
            } else {
                self.map.tables.first_copied(low..=high)
            };
            let Some((table_id, tree)) = found else {
                self.pending = None;
                return None;
            };
            self.pending = if from_back {
                (table_id > low).then(|| (low, table_id - 1))
            } else {
                (table_id < high).then(|| (table_id + 1, high))
            };
            let first_row = if table_id == self.start.0 {
                self.start.1
            } else {
                i64::MIN
            };
            let last_row = if table_id == self.end.0 {
                self.end.1
            } else {
                i64::MAX
            };
            if first_row > last_row {
                continue;
            }
            // SAFETY: as in `TableRows::table`. The walk takes a count on the tree below,
            // before the caller lets the reference outlive its use of the map.
            let tree = unsafe { tree.0.as_ref() };
            return Some(TableWalk {
                table_id: MVTableId(table_id),
                rows: tree.rows.range_cloned(first_row..=last_row),
                _hold: WalkHold::new(tree),
            });
        }
    }
}

impl<'a, A: ConcurrentAllocator> Iterator for RowRange<'a, A> {
    type Item = RowEntry<'a, A>;

    fn next(&mut self) -> Option<RowEntry<'a, A>> {
        if self.start == self.end {
            return self.take_only_row();
        }
        let map = self.map;
        loop {
            if let Some(walk) = &mut self.front {
                if let Some(row) = walk.rows.next() {
                    return Some(walk.entry(map, row));
                }
                self.front = None;
            }
            match self.walk_next_table(false) {
                Some(walk) => self.front = Some(walk),
                None => {
                    // The back end walks the last table that is left.
                    let walk = self.back.as_mut()?;
                    let row = walk.rows.next()?;
                    return Some(walk.entry(map, row));
                }
            }
        }
    }
}

impl<'a, A: ConcurrentAllocator> DoubleEndedIterator for RowRange<'a, A> {
    fn next_back(&mut self) -> Option<RowEntry<'a, A>> {
        if self.start == self.end {
            return self.take_only_row();
        }
        let map = self.map;
        loop {
            if let Some(walk) = &mut self.back {
                if let Some(row) = walk.rows.next_back() {
                    return Some(walk.entry(map, row));
                }
                self.back = None;
            }
            match self.walk_next_table(true) {
                Some(walk) => self.back = Some(walk),
                None => {
                    // The front end walks the first table that is left.
                    let walk = self.front.as_mut()?;
                    let row = walk.rows.next_back()?;
                    return Some(walk.entry(map, row));
                }
            }
        }
    }
}

/// A cursor over [`TableRows`] that a caller moves forward to keys in ascending order,
/// as a checkpoint does with the rows of its write set. A step to a key a few entries
/// ahead takes no search of the map.
pub(super) struct RowCursor<'a, A: ConcurrentAllocator> {
    map: &'a TableRows<A>,
    walk: Option<RowRange<'a, A>>,
    current: Option<RowEntry<'a, A>>,
}

impl<'a, A: ConcurrentAllocator> RowCursor<'a, A> {
    const NEAR_STEPS: usize = 8;

    pub(super) fn new(map: &'a TableRows<A>) -> Self {
        Self {
            map,
            walk: None,
            current: None,
        }
    }

    /// The chain of `key`. Unlike [`Self::advance_to`], finds a key that the cursor has
    /// passed.
    pub(super) fn seek(&mut self, key: &RowID) -> Option<&RowVersions<A>> {
        if self.advance_to(key).is_none() {
            // Without a walk, `advance_to` searches the map.
            self.walk = None;
            self.current = None;
        }
        self.advance_to(key)
    }

    /// The chain of `key`. Only moves forward, so it gives `None` for a key that the
    /// cursor has passed.
    pub(super) fn advance_to(&mut self, key: &RowID) -> Option<&RowVersions<A>> {
        let mut steps = 0;
        let mut near = false;
        while let (Some(walk), Some(current)) = (self.walk.as_mut(), self.current.as_ref()) {
            match current.key().cmp(key) {
                std::cmp::Ordering::Equal => {
                    near = true;
                    break;
                }
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Less if steps < Self::NEAR_STEPS => {
                    self.current = walk.next();
                    steps += 1;
                }
                std::cmp::Ordering::Less => break,
            }
        }
        if !near {
            let mut walk = self
                .map
                .range((Bound::Included(key.clone()), Bound::Unbounded));
            self.current = walk.next();
            self.walk = Some(walk);
        }
        self.current
            .as_ref()
            .filter(|current| current.key() == key)
            .map(|current| current.value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc::TursoAllocator;

    fn row(table: i64, row: i64) -> RowID {
        RowID::new(MVTableId(table), RowKey::Int(row))
    }

    fn map_of(rows: &[(i64, i64)]) -> TableRows<TursoAllocator> {
        let map = TableRows::new_in(TursoAllocator);
        for &(table, row_id) in rows {
            map.insert(row(table, row_id), chain());
        }
        map
    }

    fn keys<'a>(entries: impl Iterator<Item = RowEntry<'a, TursoAllocator>>) -> Vec<(i64, i64)> {
        entries
            .map(|entry| (entry.key().table_id.0, row_of(entry.key())))
            .collect()
    }

    /// Ranges over several tables give the same keys as a sorted list does, from the
    /// front, from the back, and from both ends at once.
    #[test]
    fn range_matches_sorted_keys() {
        let rows = [
            (-5, i64::MIN),
            (-5, 3),
            (-5, i64::MAX),
            (-3, -1),
            (-3, 0),
            (-3, 7),
            (-2, 1),
            (-2, 2),
            (-1, 5),
        ];
        let map = Box::leak(Box::new(map_of(&rows)));
        // Only the kind of the row key of a bound matters to a range.
        let info =
            Arc::new(crate::types::IndexInfo::new(std::iter::empty(), true, 0, false).unwrap());
        let record = |table| {
            let payload =
                crate::types::ImmutableRecord::from_values(&[] as &[crate::types::Value], 0)
                    .unwrap();
            let key = super::super::SortableIndexKey::new_from_payload_in(
                &payload,
                info.clone(),
                TursoAllocator,
            )
            .unwrap();
            RowID::new(MVTableId(table), RowKey::Record(Arc::new(key)))
        };
        let probes = [
            row(-6, 0),
            row(-5, i64::MIN),
            row(-5, 3),
            row(-5, i64::MAX),
            record(-5),
            row(-4, 0),
            row(-3, 0),
            row(-3, 8),
            record(-3),
            row(-2, 2),
            row(-1, 5),
            record(-1),
        ];
        let sorted: Vec<RowID> = rows.iter().map(|&(t, r)| row(t, r)).collect();
        let bounds = |probe: &RowID| {
            [
                Bound::Included(probe.clone()),
                Bound::Excluded(probe.clone()),
                Bound::Unbounded,
            ]
        };
        for low in &probes {
            for high in &probes {
                for start in bounds(low) {
                    for end in bounds(high) {
                        let range = (start.clone(), end.clone());
                        let want: Vec<(i64, i64)> = sorted
                            .iter()
                            .filter(|id| range.contains(*id))
                            .map(|id| (id.table_id.0, row_of(id)))
                            .collect();
                        assert_eq!(keys(map.range(range.clone())), want, "{range:?}");
                        let mut back = keys(map.range(range.clone()).rev());
                        back.reverse();
                        assert_eq!(back, want, "{range:?} from the back");
                        // Both ends at once, one step from each in turn.
                        let mut walk = map.range(range.clone());
                        let (mut front, mut rear) = (Vec::new(), Vec::new());
                        loop {
                            match walk.next() {
                                Some(entry) => front.push(entry),
                                None => break,
                            }
                            match walk.next_back() {
                                Some(entry) => rear.push(entry),
                                None => break,
                            }
                        }
                        let mut both = keys(front.into_iter());
                        both.extend(keys(rear.into_iter().rev()));
                        assert_eq!(both, want, "{range:?} from both ends");
                    }
                }
            }
        }
    }

    fn chain() -> RowVersions<TursoAllocator> {
        Arc::new(VersionSlot::new(
            <RowVersionChain<TursoAllocator> as crate::alloc::TursoVecInExt<_, _>>::new_in(
                TursoAllocator,
            ),
        ))
    }

    fn version() -> super::super::RowVersion {
        super::super::RowVersion::new(1, None, None, None, false)
    }

    /// The GC walk visits each chain once, across tables and past its batches, and
    /// removes the entries whose chains it leaves empty.
    #[test]
    fn chain_walk_visits_each_chain_and_removes_the_emptied() {
        let mut rows: Vec<(i64, i64)> = (1..=200).map(|row_id| (-3, row_id)).collect();
        rows.extend([(-2, 5), (-1, 1), (-1, 2)]);
        let map = map_of(&rows);
        // The chains of even row ids keep a version.
        for &(table, row_id) in &rows {
            if row_id % 2 == 0 {
                map.get(&row(table, row_id))
                    .unwrap()
                    .value()
                    .write()
                    .push(version());
            }
        }
        let emptied = map.get(&row(-3, 1)).unwrap();
        // Another thread holds one chain for a while, so the walk visits it after a scan.
        let held = map.get(&row(-3, 100)).unwrap().value().clone();
        let holding = std::sync::Barrier::new(2);
        let mut visits = 0;
        let walk = std::thread::scope(|scope| {
            scope.spawn(|| {
                let _guard = held.write();
                holding.wait();
                std::thread::sleep(std::time::Duration::from_millis(20));
            });
            holding.wait();
            map.for_each_chain_mut(.., usize::MAX, true, |_| false, |_| visits += 1)
        });
        assert_eq!(visits, rows.len());
        assert_eq!(walk.visited, rows.len());
        assert_eq!(walk.last, Some(row(-1, 2)));
        let kept: Vec<(i64, i64)> = rows
            .iter()
            .copied()
            .filter(|(_, row_id)| row_id % 2 == 0)
            .collect();
        assert_eq!(keys(map.iter()), kept);
        assert!(emptied.is_removed());
    }

    /// A GC walk stops after `limit` entries, a walk from where it stopped visits the
    /// rest, and a walk skips the tables that `skip_table` names.
    #[test]
    fn chain_walk_stops_at_limit_and_skips_tables() {
        let rows: Vec<(i64, i64)> = [-2, -1]
            .into_iter()
            .flat_map(|table| (1..=100).map(move |row_id| (table, row_id)))
            .collect();
        let map = map_of(&rows);
        let first = map.for_each_chain_mut(.., 150, false, |_| false, |_| {});
        assert_eq!(first.visited, 150);
        assert_eq!(first.last, Some(row(-1, 50)));
        let rest = map.for_each_chain_mut(
            (Bound::Excluded(row(-1, 50)), Bound::Unbounded),
            150,
            false,
            |_| false,
            |_| {},
        );
        assert_eq!(rest.visited, 50);
        assert_eq!(rest.last, Some(row(-1, 100)));
        assert_eq!(map.len(), 200);

        let walk = map.for_each_chain_mut(.., usize::MAX, true, |table| table.0 == -2, |_| {});
        assert_eq!(walk.visited, 100);
        let table_two: Vec<(i64, i64)> = (1..=100).map(|row_id| (-2, row_id)).collect();
        assert_eq!(keys(map.iter()), table_two);
    }

    /// `free_empty_trees` frees the trees of the tables that have no entry, but not a
    /// tree that a walk holds. An insert after that makes a new tree.
    #[test]
    fn free_empty_trees_keeps_trees_with_entries_or_walks() {
        let map = map_of(&[(-3, 1), (-2, 1), (-2, 2), (-1, 1)]);
        let mut walk = map.range(row(-2, 1)..=row(-2, 2));
        assert_eq!(walk.next().map(|entry| row_of(entry.key())), Some(1));
        map.remove_table(MVTableId(-3));
        map.remove_table(MVTableId(-2));
        // SAFETY: no other thread uses the map.
        assert_eq!(unsafe { map.free_empty_trees() }, 1);
        assert_eq!(map.tree_count(), 2);
        assert!(walk.next().is_none());
        drop(walk);
        // SAFETY: as above.
        assert_eq!(unsafe { map.free_empty_trees() }, 1);
        assert_eq!(map.tree_count(), 1);
        map.insert(row(-3, 7), chain());
        assert_eq!(map.tree_count(), 2);
        assert_eq!(keys(map.iter()), vec![(-3, 7), (-1, 1)]);
    }

    #[test]
    fn get_insert_remove() {
        let map = map_of(&[(-2, 1), (-1, 1)]);
        assert_eq!(map.len(), 2);
        assert!(map.get(&row(-2, 1)).is_some());
        assert!(map.get(&row(-3, 1)).is_none());
        let entry = map.get(&row(-2, 1)).unwrap();
        assert!(entry.remove());
        assert!(entry.is_removed());
        assert!(!entry.remove());
        assert!(map.get(&row(-2, 1)).is_none());
        assert!(!map.is_empty());
        map.clear();
        assert!(map.is_empty());
        assert_eq!(map.len(), 0);
    }
}
