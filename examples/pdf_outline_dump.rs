//! 用法: cargo run --example pdf_outline_dump -- <file.pdf>
//! 打印 PDF 书签目录提取结果,用于诊断真实文件。
use std::path::Path;

fn main() {
    let path = std::env::args().nth(1).expect("usage: pdf_outline_dump <file.pdf>");
    let path = Path::new(&path);
    let pages = sepiola::reader::pdf::page_count(path).unwrap_or(0);
    println!("page_count: {pages}");
    let entries = sepiola::reader::pdf::extract_outline(path, pages.max(usize::MAX / 2));
    println!("outline entries: {}", entries.len());
    for e in entries.iter().take(40) {
        println!("  level={} chapter={} title={:?}", e.level, e.chapter, e.title);
    }
    let detected = sepiola::reader::pdf::detect_outline(path, pages.max(1));
    println!("detected entries: {}", detected.len());
    for e in detected.iter().take(40) {
        println!("  level={} chapter={} title={:?}", e.level, e.chapter, e.title);
    }
    for p in [1usize, 15, 21] {
        match sepiola::reader::pdf::page_text_layout(path, p) {
            Ok(t) => println!(
                "page {p}: {} lines, {} chars, w={} h={}, first={:?}",
                t.lines.len(),
                t.lines.iter().map(|l| l.chars.len()).sum::<usize>(),
                t.width,
                t.height,
                t.lines.first().map(|l| &l.text)
            ),
            Err(e) => println!("page {p}: ERR {e}"),
        }
    }
}
