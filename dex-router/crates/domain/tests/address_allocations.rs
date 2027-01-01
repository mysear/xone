use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use xone_domain::protocols::validate_address;

struct CountingAllocator;

thread_local! {
    // Count only the test thread and only inside the measured region.
    static COUNT: Cell<Option<usize>> = const { Cell::new(None) };
}

fn record() {
    COUNT.with(|count| {
        if let Some(n) = count.get() {
            count.set(Some(n + 1));
        }
    });
}

// SAFETY: all operations pass the original pointers, layouts and sizes to System.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record();
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

#[test]
fn valid_addresses_do_not_allocate() {
    COUNT.set(Some(0));
    let control = black_box(String::from("allocator control"));
    assert!(COUNT.replace(None).unwrap() > 0);
    drop(control);

    COUNT.set(Some(0));
    for address in [
        "0x0000000000000000000000000000000000000000",
        "0x0123456789abcdef0123456789abcdef01234567",
        "0xffffffffffffffffffffffffffffffffffffffff",
    ] {
        black_box(validate_address(black_box(address))).unwrap();
    }
    assert_eq!(COUNT.replace(None), Some(0));
}
