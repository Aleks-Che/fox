//! Query heaps, and with `VICTORY_QUERIES=1` (off) real occlusion answers ([`occlusion`]).
//! Off, no query runs on the card and a resolve writes fixed values (`list.rs`
//! `resolve_queries`): every object a title tests is visible.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUERY_HEAP, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const HEAP_IIDS: [Iid; 4] = [
    guid(
        0x0d9658ae,
        0xed45,
        0x469e,
        [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Desc {
    kind: u32,
    count: u32,
    nodes: u32,
}

#[repr(C)]
struct Heap {
    object: Object,
    desc: Desc,
}

/// Device method.
pub(crate) extern "system" fn create(
    _: This,
    desc: *const Desc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "query heap");
    let heap = Box::new(Heap {
        object: Object::new(&FUNCTIONS),
        desc,
    });
    let made = object::hand_out(QUERY_HEAP, heap, iid, &HEAP_IIDS, out);
    // Its description by address, for occlusion queries recorded now and translated later
    // (thin lists): they never look into the title's object then.
    #[cfg(windows)]
    if made == object::S_OK && desc.kind == 0 {
        // SAFETY: `out` was just written with the heap.
        occlusion::made(unsafe { *out }, desc.count);
    }
    made
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUERY_HEAP,
        iid,
        object::is(iid, &HEAP_IIDS).then_some(this),
        out,
    )
}
extern "system" fn release(this: This) -> u32 {
    let left = object::release_boxed::<Heap>(this);
    #[cfg(windows)]
    if left == 0 {
        occlusion::gone(this);
    }
    left
}

/// IUnknown 3, object 4, device child 1.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<QUERY_HEAP, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

/// Real occlusion answers (`VICTORY_QUERIES=1`; off by default, `=0` the kill switch). After
/// SandBar 471d05c4 (Codex, GPL-3.0, as this), adapted: a title query runs as a host occlusion
/// query in the same host list, its end resolves it into that list's read-back buffer, and a
/// title resolve in the same host list after that end writes the measured value when the list has
/// run. Any other case answers "visible" as before, never "hidden": a resolve in another list, a
/// begin and end split across lists or of different kinds, a draw dropped while the query was
/// open, the list's read-back slots used up, a lost device. Answers are of the current submission,
/// never a value left from an earlier frame (nothing is kept between lists).
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) mod occlusion {
    use crate::object::This;
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use windows::Win32::Graphics::Direct3D12::*;

    /// Read-back slots of 8 bytes a host list has (more queries in one list answer visible).
    pub(crate) const READBACK_SLOTS: usize = 1024;

    /// Whether real answers are asked for (`VICTORY_QUERIES=1`).
    pub(crate) fn enabled() -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_QUERIES").is_some_and(|v| v == "1"))
    }

    /// Why an answer was "visible" without a measurement ([`Recording::answer`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Late {
        /// No end of this query in this host list before the resolve (begun or ended elsewhere,
        /// or resolved in another list).
        NotHere,
        /// Its begin and end were of different kinds, or begun twice before an end.
        Mismatch,
        /// A draw was dropped while it was open (it would count samples we did not draw).
        Dropped,
        /// The list's read-back slots were used up.
        Full,
        /// The device was lost when the list's writes ran.
        Lost,
    }

    const LATE_NAMES: [&str; 5] = [
        "not in this list",
        "kind mismatch",
        "draw dropped",
        "slots used up",
        "device lost",
    ];

    fn late_index(why: Late) -> usize {
        match why {
            Late::NotHere => 0,
            Late::Mismatch => 1,
            Late::Dropped => 2,
            Late::Full => 3,
            Late::Lost => 4,
        }
    }

    /// Counts since the start: begun, measured (resolved into read-back), answered from a
    /// measurement (hidden, visible), answered visible without one (by [`Late`]).
    static BEGUN: AtomicU64 = AtomicU64::new(0);
    static MEASURED: AtomicU64 = AtomicU64::new(0);
    static HIDDEN: AtomicU64 = AtomicU64::new(0);
    static SEEN: AtomicU64 = AtomicU64::new(0);
    static LATE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

    pub(crate) fn late(why: Late) {
        LATE[late_index(why)].fetch_add(1, Relaxed);
    }

    /// A measured answer was written: `value` samples (or 0/1 for binary occlusion).
    pub(crate) fn answered(value: u64) {
        if value == 0 { &HIDDEN } else { &SEEN }.fetch_add(1, Relaxed);
    }

    /// The line every 5 s while on, with what came since the last and the totals.
    pub(crate) fn line() {
        static LAST: std::sync::Mutex<(Option<std::time::Instant>, [u64; 9])> =
            std::sync::Mutex::new((None, [0; 9]));
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        if last.0.is_some_and(|t| now.duration_since(t).as_secs() < 5) {
            return;
        }
        last.0 = Some(now);
        let all = [
            BEGUN.load(Relaxed),
            MEASURED.load(Relaxed),
            HIDDEN.load(Relaxed),
            SEEN.load(Relaxed),
            LATE[0].load(Relaxed),
            LATE[1].load(Relaxed),
            LATE[2].load(Relaxed),
            LATE[3].load(Relaxed),
            LATE[4].load(Relaxed),
        ];
        let d: Vec<u64> = all.iter().zip(last.1.iter()).map(|(a, b)| a - b).collect();
        last.1 = all;
        if d.iter().all(|&v| v == 0) {
            return;
        }
        let late: Vec<String> = (0..5)
            .filter(|&k| d[4 + k] != 0)
            .map(|k| format!("{} {}", d[4 + k], LATE_NAMES[k]))
            .collect();
        tracing::info!(
            begun = d[0],
            measured = d[1],
            hidden = d[2],
            visible = d[3],
            late = d[4..].iter().sum::<u64>(),
            "occlusion queries (VICTORY_QUERIES), last 5 s: {} begun, {} answered from a measurement ({} hidden, {} visible), {} answered visible without one ({})",
            d[0],
            d[2] + d[3],
            d[2],
            d[3],
            d[4..].iter().sum::<u64>(),
            if late.is_empty() {
                "-".to_string()
            } else {
                late.join(", ")
            }
        );
    }

    /// The title's occlusion heaps by address: their query count and, from their first query, the
    /// host heap. A query is recorded with the title heap's address only and translated later
    /// (thin lists), when the title may have let the heap go: nothing then looks into the title's
    /// object. An address used again for a new heap names the new one; begin, end and resolve of
    /// one list name the same, so an answer is still that list's own measurement. The lists that
    /// used a host heap keep it alive ([`crate::host::HostList::keep`]).
    static HEAPS: std::sync::Mutex<Option<HashMap<usize, (u32, Option<ID3D12QueryHeap>)>>> =
        std::sync::Mutex::new(None);

    /// A title occlusion heap of `count` queries was made at `heap`.
    pub(crate) fn made(heap: This, count: u32) {
        HEAPS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(heap as usize, (count, None));
    }

    /// The title heap at `heap` was let go.
    pub(crate) fn gone(heap: This) {
        if let Some(map) = HEAPS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            map.remove(&(heap as usize));
        }
    }

    /// The host heap for the title occlusion heap at `heap`, if it holds `index`.
    fn native(heap: This, index: u32) -> Option<ID3D12QueryHeap> {
        let mut heaps = HEAPS.lock().unwrap_or_else(|e| e.into_inner());
        let (count, native) = heaps.as_mut()?.get_mut(&(heap as usize))?;
        if index >= *count {
            return None;
        }
        if native.is_none() {
            let host = crate::host::host()?;
            let desc = D3D12_QUERY_HEAP_DESC {
                Type: D3D12_QUERY_HEAP_TYPE_OCCLUSION,
                Count: *count,
                NodeMask: 0,
            };
            let mut made = None;
            // SAFETY: an occlusion heap description for our device.
            unsafe { host.device.CreateQueryHeap(&desc, &mut made) }.ok()?;
            *native = made;
        }
        native.clone()
    }

    struct Open {
        heap: ID3D12QueryHeap,
        kind: u32,
        mismatch: bool,
        dropped: bool,
    }

    /// A host list's queries while it is recorded (reset with the list).
    #[derive(Default)]
    pub(crate) struct Recording {
        /// Begun and not yet ended, by (title heap, index).
        open: HashMap<(usize, u32), Open>,
        /// Ended in this list: the query kind and where its result lands in the read-back buffer,
        /// or why it has none.
        ended: HashMap<(usize, u32), (u32, Result<usize, Late>)>,
        /// Read-back slots used.
        used: usize,
        /// The list's read-back buffer and its mapping, made at the first end.
        readback: Option<(ID3D12Resource, usize)>,
    }

    // SAFETY: D3D12 objects are free-threaded; the mapping is the list's own.
    unsafe impl Send for Recording {}

    impl Recording {
        /// `BeginQuery(heap, kind, index)` at this place of `list`.
        pub(crate) fn begin(
            &mut self,
            list: &ID3D12GraphicsCommandList,
            heap: This,
            kind: u32,
            index: u32,
        ) -> Option<ID3D12QueryHeap> {
            let native = native(heap, index)?;
            let key = (heap as usize, index);
            self.ended.remove(&key);
            if let Some(open) = self.open.get_mut(&key) {
                open.mismatch = true;
                return None;
            }
            BEGUN.fetch_add(1, Relaxed);
            // SAFETY: an open direct list; an index inside the heap (checked by `native`).
            unsafe { list.BeginQuery(&native, D3D12_QUERY_TYPE(kind as i32), index) };
            self.open.insert(
                key,
                Open {
                    heap: native.clone(),
                    kind,
                    mismatch: false,
                    dropped: false,
                },
            );
            Some(native)
        }

        /// `EndQuery(heap, kind, index)` at this place of `list`: the result resolved into the
        /// list's read-back buffer when it is whole.
        pub(crate) fn end(
            &mut self,
            list: &ID3D12GraphicsCommandList,
            heap: This,
            kind: u32,
            index: u32,
        ) -> Option<ID3D12QueryHeap> {
            let key = (heap as usize, index);
            let open = self.open.remove(&key)?;
            // SAFETY: the begin was recorded in this list.
            unsafe { list.EndQuery(&open.heap, D3D12_QUERY_TYPE(open.kind as i32), index) };
            let result = if open.mismatch || open.kind != kind {
                Err(Late::Mismatch)
            } else if open.dropped {
                Err(Late::Dropped)
            } else if self.used == READBACK_SLOTS {
                Err(Late::Full)
            } else {
                match self.readback() {
                    Some((buffer, base)) => {
                        let offset = self.used * 8;
                        self.used += 1;
                        MEASURED.fetch_add(1, Relaxed);
                        // SAFETY: this list ended the query; the slot is the list's until it is reset.
                        unsafe {
                            list.ResolveQueryData(
                                &open.heap,
                                D3D12_QUERY_TYPE(kind as i32),
                                index,
                                1,
                                &buffer,
                                offset as u64,
                            );
                        }
                        Ok(base + offset)
                    }
                    None => Err(Late::Full),
                }
            };
            self.ended.insert(key, (kind, result));
            Some(open.heap)
        }

        /// Where the result of query `index` of `heap` of kind `kind` lands in this list, for a
        /// resolve recorded now; or why it has none (the answer is then "visible").
        pub(crate) fn answer(&self, heap: This, kind: u32, index: u32) -> Result<usize, Late> {
            match self.ended.get(&(heap as usize, index)) {
                Some(&(k, result)) if k == kind => result,
                Some(_) => Err(Late::Mismatch),
                None => Err(Late::NotHere),
            }
        }

        /// A draw was dropped: every query open now counts samples we did not draw.
        pub(crate) fn taint(&mut self) {
            for open in self.open.values_mut() {
                open.dropped = true;
            }
        }

        /// Before the list closes: open queries are ended (D3D12 asks for balance); a resolve of
        /// them answers visible.
        pub(crate) fn close(&mut self, list: &ID3D12GraphicsCommandList) {
            for ((_, index), open) in self.open.drain() {
                // SAFETY: the begin was recorded in this list.
                unsafe { list.EndQuery(&open.heap, D3D12_QUERY_TYPE(open.kind as i32), index) };
            }
        }

        /// The list's read-back buffer (kept mapped for its life).
        fn readback(&mut self) -> Option<(ID3D12Resource, usize)> {
            if self.readback.is_none() {
                let buffer = crate::host::host()?.read_back_buffer((READBACK_SLOTS * 8) as u64)?;
                let mut data = std::ptr::null_mut();
                // SAFETY: read-back memory, mapped once for the buffer's life.
                unsafe { buffer.Map(0, None, Some(&mut data)) }.ok()?;
                if data.is_null() {
                    return None;
                }
                self.readback = Some((buffer, data as usize));
            }
            self.readback.clone()
        }

        /// Everything forgotten but the read-back buffer (the list was reset: its writes ran).
        pub(crate) fn reset(&mut self) {
            self.open.clear();
            self.ended.clear();
            self.used = 0;
        }
    }

    /// Whether the device is lost, asked at most once in 100 ms (a measured answer read after a
    /// loss would be zeros: "hidden").
    pub(crate) fn device_lost() -> bool {
        static LAST: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
            std::sync::Mutex::new(None);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, lost)) = *last
            && (lost || at.elapsed().as_millis() < 100)
        {
            return lost;
        }
        // SAFETY: a status query on our live device.
        let lost =
            crate::host::host().is_none_or(|h| unsafe { h.device.GetDeviceRemovedReason() }.is_err());
        *last = Some((std::time::Instant::now(), lost));
        lost
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_resolve_without_an_end_in_this_list_is_not_measured() {
            let r = Recording::default();
            assert_eq!(r.answer(std::ptr::null(), 0, 3), Err(Late::NotHere));
        }

        #[test]
        fn an_end_of_another_kind_or_a_dropped_draw_answers_visible() {
            let mut r = Recording::default();
            let h = 0x1000 as This;
            r.ended.insert((h as usize, 1), (0, Ok(0x5000)));
            assert_eq!(r.answer(h, 0, 1), Ok(0x5000));
            assert_eq!(
                r.answer(h, 1, 1),
                Err(Late::Mismatch),
                "measured as occlusion, resolved as binary"
            );
            r.ended.insert((h as usize, 2), (0, Err(Late::Dropped)));
            assert_eq!(r.answer(h, 0, 2), Err(Late::Dropped));
            // A reset forgets every answer: nothing is kept for a later list.
            r.reset();
            assert_eq!(r.answer(h, 0, 1), Err(Late::NotHere));
        }

        #[test]
        fn a_heap_is_known_by_its_address_until_it_goes() {
            let h = 0x7000_1230 as This;
            made(h, 4);
            let known = |h: This| {
                HEAPS
                    .lock()
                    .unwrap()
                    .as_ref()
                    .and_then(|m| m.get(&(h as usize)).map(|e| e.0))
            };
            assert_eq!(known(h), Some(4));
            // Past its count: no host heap, the answer stays visible.
            assert!(native(h, 4).is_none());
            gone(h);
            assert_eq!(known(h), None);
            assert!(native(h, 0).is_none(), "a heap let go is never looked into");
        }

        #[test]
        fn the_late_counts_have_a_name_each() {
            for (k, why) in [
                Late::NotHere,
                Late::Mismatch,
                Late::Dropped,
                Late::Full,
                Late::Lost,
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(late_index(why), k);
                assert!(!LATE_NAMES[k].is_empty());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{E_NOINTERFACE, E_POINTER, S_FALSE, S_OK, slot};

    #[test]
    fn null_descriptions_are_rejected() {
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), std::ptr::null(), &HEAP_IIDS[0], &mut heap),
            E_INVALIDARG
        );
        assert!(heap.is_null());
        // The description is checked first: a probe with no room for the
        // heap fails on it rather than answering S_FALSE.
        assert_eq!(
            create(
                std::ptr::null(),
                std::ptr::null(),
                &HEAP_IIDS[0],
                std::ptr::null_mut()
            ),
            E_INVALIDARG
        );
    }

    #[test]
    fn creation_without_an_out_pointer_only_probes() {
        let desc = Desc {
            kind: 1, // timestamps
            count: 64,
            nodes: 0,
        };
        // A known interface with no out pointer asks whether creation would
        // succeed; the heap is dropped instead of handed out.
        assert_eq!(
            create(std::ptr::null(), &desc, &HEAP_IIDS[0], std::ptr::null_mut()),
            S_FALSE
        );
        // A null interface id is tolerated: no interface, no heap.
        let mut heap = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &desc, std::ptr::null(), &mut heap),
            E_NOINTERFACE
        );
        assert!(heap.is_null());
    }

    #[test]
    fn heaps_answer_their_interfaces_and_count_references() {
        let desc = Desc {
            kind: 0, // occlusion
            count: 8,
            nodes: 0,
        };
        let null = std::ptr::null();
        let mut heap = null;
        assert_eq!(create(null, &desc, &HEAP_IIDS[0], &mut heap), S_OK);
        assert!(!heap.is_null());
        let query = slot::<extern "system" fn(This, *const Iid, *mut This) -> HRESULT>(heap, 0x0);
        // Every interface the heap answers to hands out the same object.
        for iid in &HEAP_IIDS {
            let mut out = null;
            assert_eq!(query(heap, iid, &mut out), S_OK);
            assert_eq!(out as usize, heap as usize);
        }
        // An unknown interface writes null behind and reports it missing.
        let unknown = [0u8; 16];
        let mut out = heap;
        assert_eq!(query(heap, &unknown, &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // A null interface id is tolerated rather than matched.
        let mut out = heap;
        assert_eq!(query(heap, std::ptr::null(), &mut out), E_NOINTERFACE);
        assert!(out.is_null());
        // No room for the answer is a pointer error.
        assert_eq!(query(heap, &unknown, std::ptr::null_mut()), E_POINTER);
        // References: one from creation, four from the queries, one added;
        // each release hands back what is left, the last frees the heap.
        assert_eq!(slot::<extern "system" fn(This) -> u32>(heap, 0x8)(heap), 6);
        let release = slot::<extern "system" fn(This) -> u32>(heap, 0x10);
        for left in [5, 4, 3, 2, 1, 0] {
            assert_eq!(release(heap), left);
        }
    }
}
