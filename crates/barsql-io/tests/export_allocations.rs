use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell as Counter;

use barsql_db::Cell;
use barsql_io::{ExportFormat, Exporter};

struct Counting;

thread_local! {
    static ALLOCATIONS: Counter<usize> = const { Counter::new(0) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn export_rows_allocate_less_than_once_per_cell() {
    const ROWS: usize = 2000;
    let columns: Vec<String> = (0..8).map(|i| format!("c{i}")).collect();
    let types = vec![String::from("text"); columns.len()];
    let row = [
        Cell::Text("plain"),
        Cell::Text("needs, quoting \"here\""),
        Cell::Text("=formula"),
        Cell::Number("12.5"),
        Cell::Bool(true),
        Cell::Null,
        Cell::Text("a|b\r\nc"),
        Cell::Text(""),
    ];
    for format in [ExportFormat::Text, ExportFormat::Csv, ExportFormat::Markdown, ExportFormat::Json] {
        let mut exporter = Exporter::new(format, &columns, &types, None, None, usize::MAX);
        let before = ALLOCATIONS.with(Counter::get);
        for _ in 0..ROWS {
            assert!(exporter.push(&row).is_none());
        }
        let allocations = ALLOCATIONS.with(Counter::get) - before;
        // Only the output buffer grows; the old path built three or four Strings per cell.
        assert!(allocations < 64, "{format:?}: {allocations} allocations for {ROWS} rows");
        assert!(exporter.finish().is_some_and(|chunk| chunk.rows == ROWS));
    }
}
