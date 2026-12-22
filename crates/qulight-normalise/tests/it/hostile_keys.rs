//! Flattened attribute keys from hostile senders must not blow up memory or the stack.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use qulight_normalise::value::{AnyValue, Attributes, KeyValue};

/// Counts the bytes allocated so a test can bound the cost of one call.
///
/// The count is per thread: this file shares its test binary (and so this allocator) with
/// the other normaliser tests, which run at the same time on other threads.
struct Counting;

thread_local! {
    // `const` and no destructor: reading it never allocates, so the allocator may use it.
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

fn allocated() -> usize {
    ALLOCATED.with(Cell::get)
}

#[allow(
    unsafe_code,
    reason = "a counting allocator needs it; it only forwards to the system allocator"
)]
// SAFETY: every call forwards to `System` with the caller's own arguments.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // `try_with`: a thread being torn down may still allocate.
        let _ = ALLOCATED.try_with(|n| n.set(n.get() + layout.size()));
        // SAFETY: same layout contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System.alloc` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn str_attr(key: String) -> KeyValue {
    KeyValue::new(key, AnyValue::Str("v".into()))
}

#[test]
fn many_parts_in_one_key_do_not_overflow_the_stack() {
    // 200k dot-separated parts used to recurse 200k frames deep and abort the process.
    let key = format!("llm.tools.{}a", "a.".repeat(200_000));
    let attrs = Attributes(vec![str_attr(key)]);
    assert!(attrs.unflatten("llm.tools").is_none());
}

#[test]
fn high_indexes_do_not_allocate_large_arrays() {
    // Each key named index 9999 under its own parent, which used to allocate 10k slots
    // (320 KB) per key: 2,000 keys cost about 640 MB.
    let attrs = Attributes(
        (0..2_000)
            .map(|n| str_attr(format!("llm.tools.k{n}.9999")))
            .collect(),
    );
    let before = allocated();
    let tree = attrs.unflatten("llm.tools").expect("tree");
    let spent = allocated() - before;
    assert!(spent < 16 << 20, "unflatten allocated {spent} bytes");
    assert_eq!(tree["k7"], serde_json::json!(["v"]));
}

#[test]
fn indexes_out_of_order_still_make_an_ordered_array() {
    let attrs = Attributes(vec![
        str_attr("p.10.role".into()),
        str_attr("p.2.role".into()),
        str_attr("p.0.role".into()),
    ]);
    let tree = attrs.unflatten("p").expect("tree");
    assert_eq!(
        tree,
        serde_json::json!([{"role":"v"},{"role":"v"},{"role":"v"}])
    );
}
