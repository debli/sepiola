//! PDF 阅读：优先系统 `mutool` 提取文本层（回退 `pdf-extract`）。
//!
//! 界面采用页面渲染模式：每章对应 PDF 的一页，正文文本层保留（供 AI 分析），
//! 显示则由 GUI 通过 `render_page_png` 按页渲染成位图，保留原始版面
//! （扫描书、图表、公式都能正常显示）。文本无法对齐页数时退回段落分块。

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use lopdf::{Dictionary, Document as PdfDocument, Object, ObjectId};

use super::{BookDocument, Chapter, TocEntry};

const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// 无分页符时的分块长度（字符数），控制单页排版耗时。
const CHUNK_CHARS: usize = 4000;
/// 页面渲染的默认分辨率；GUI 首帧后会按屏幕像素自适应调整。
pub const DEFAULT_DPI: u32 = 150;

pub fn parse(path: &Path) -> Result<BookDocument, String> {
    let text = crate::pdf_text::extract_cached(path, MAX_BYTES)?;
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let title = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned());
    // 页数对得上的章节数才能保证「第 N 章 ↔ 第 N 页」的映射，页面渲染依赖它；
    // mutool 不可用或读不到页数时退回段落分块。
    let mut toc = Vec::new();
    let chapters = match page_count(path) {
        Ok(pages) if pages > 0 => {
            let mut chapters = page_chapters(&normalized, pages);
            // 书签目录优先；无书签时从文字层识别标题生成目录。
            let mut outline = extract_outline(path, chapters.len());
            if outline.is_empty() {
                outline = detect_outline(path, chapters.len());
            }
            if !outline.is_empty() {
                let mut titled: HashSet<usize> = HashSet::new();
                for entry in &outline {
                    if titled.insert(entry.chapter) {
                        chapters[entry.chapter].title = entry.title.clone();
                    }
                }
                toc = outline;
            }
            chapters
        }
        _ => chunk(&normalized),
    };
    if chapters.is_empty() {
        return Err("未解析到正文（可能是加密书籍或损坏文件）".to_string());
    }
    Ok(BookDocument {
        title,
        author: None,
        is_pdf: true,
        chapters,
        toc,
    })
}

/// 提取 PDF 书签目录（/Outlines），按文档顺序深度优先返回。
/// 无书签、加密或解析失败时返回空列表；单个条目损坏只跳过该条目，不影响其余。
pub fn extract_outline(path: &Path, chapters: usize) -> Vec<TocEntry> {
    let Ok(document) = PdfDocument::load(path) else {
        return Vec::new();
    };
    let Ok(catalog) = document.catalog() else {
        return Vec::new();
    };
    let Ok(outlines) = catalog.get(b"Outlines") else {
        return Vec::new();
    };
    let Some(root) = deref(&document, outlines).and_then(|o| o.as_dict().ok()) else {
        return Vec::new();
    };
    let pages: HashMap<ObjectId, usize> = document
        .get_pages()
        .into_iter()
        .map(|(number, id)| (id, number as usize))
        .collect();
    // 命名目标（/Dest 为名字而非数组时）需要从目录树的 Dests 表解析。
    let mut named = HashMap::new();
    let dests_tree = catalog.get(b"Dests").ok().or_else(|| {
        catalog
            .get(b"Names")
            .ok()
            .and_then(|names| deref(&document, names))
            .and_then(|names| names.as_dict().ok())
            .and_then(|names| names.get(b"Dests").ok())
    });
    if let Some(tree) = dests_tree.and_then(|tree| deref(&document, tree)) {
        collect_name_tree(&document, tree, &mut named);
    }
    let mut entries = Vec::new();
    // /Outlines 是容器节点，条目从它的 First 子节点开始。
    if let Some(first) = root
        .get(b"First")
        .ok()
        .and_then(|o| deref(&document, o))
        .and_then(|o| o.as_dict().ok())
    {
        walk_outlines(&document, first, 1, &pages, &named, chapters, &mut entries);
    }
    entries
}

/// 沿 First/Next 链深度优先遍历书签节点。
fn walk_outlines<'a>(
    document: &'a PdfDocument,
    first: &'a Dictionary,
    level: usize,
    pages: &HashMap<ObjectId, usize>,
    named: &HashMap<Vec<u8>, Object>,
    chapters: usize,
    out: &mut Vec<TocEntry>,
) {
    let mut node = first;
    // 防御损坏文件里 Next 成环：限制同层条目数与层级。
    for _ in 0..20_000 {
        if let Some(entry) = outline_entry(document, node, level, pages, named, chapters) {
            out.push(entry);
        }
        if level < 16 {
            if let Ok(first) = node.get(b"First") {
                if let Some(child) = deref(document, first).and_then(|o| o.as_dict().ok()) {
                    walk_outlines(document, child, level + 1, pages, named, chapters, out);
                }
            }
        }
        match node
            .get(b"Next")
            .ok()
            .and_then(|o| deref(document, o))
            .and_then(|o| o.as_dict().ok())
        {
            Some(next) => node = next,
            None => break,
        }
    }
}

fn outline_entry(
    document: &PdfDocument,
    node: &Dictionary,
    level: usize,
    pages: &HashMap<ObjectId, usize>,
    named: &HashMap<Vec<u8>, Object>,
    chapters: usize,
) -> Option<TocEntry> {
    let title = node
        .get(b"Title")
        .ok()
        .and_then(|o| deref(document, o))
        .and_then(|o| o.as_str().ok())
        .map(decode_pdf_string)?;
    let title = title.trim().to_string();
    if title.is_empty() {
        return None;
    }
    let page = destination_page(document, node, pages, named)?;
    (page >= 1 && page <= chapters).then_some(TocEntry {
        title,
        chapter: page - 1,
        level,
    })
}

/// 取书签节点的目标页码（1 起始）：/Dest 优先，退回 /A 的 GoTo 动作。
fn destination_page(
    document: &PdfDocument,
    node: &Dictionary,
    pages: &HashMap<ObjectId, usize>,
    named: &HashMap<Vec<u8>, Object>,
) -> Option<usize> {
    let dest = node.get(b"Dest").ok().or_else(|| {
        let action = node
            .get(b"A")
            .ok()
            .and_then(|o| deref(document, o))?
            .as_dict()
            .ok()?;
        let kind = action.get(b"S").ok().and_then(|s| s.as_name_str().ok())?;
        (kind == "GoTo").then(|| action.get(b"D").ok()).flatten()
    })?;
    let dest = deref(document, dest)?;
    match dest {
        Object::Array(items) => page_reference(items.first()?, pages),
        Object::String(_, _) | Object::Name(_) => {
            let key = dest.as_str().ok()?;
            let value = deref(document, named.get(key)?)?;
            match value {
                Object::Array(items) => page_reference(items.first()?, pages),
                other => page_reference(other, pages),
            }
        }
        _ => None,
    }
}

fn page_reference(object: &Object, pages: &HashMap<ObjectId, usize>) -> Option<usize> {
    pages.get(&object.as_reference().ok()?).copied()
}

/// 解引用对象；引用链最多跟踪 8 层，防止损坏文件死循环。
fn deref<'a>(document: &'a PdfDocument, object: &'a Object) -> Option<&'a Object> {
    let mut current = object;
    for _ in 0..8 {
        match current {
            Object::Reference(id) => current = document.get_object(*id).ok()?,
            other => return Some(other),
        }
    }
    None
}

/// 收集命名目标树（/Names 数组或 /Kids 子树）到扁平映射。
fn collect_name_tree(document: &PdfDocument, node: &Object, map: &mut HashMap<Vec<u8>, Object>) {
    let Ok(dict) = node.as_dict() else { return };
    if let Ok(Object::Array(items)) = dict.get(b"Names") {
        for pair in items.chunks(2) {
            if pair.len() == 2 {
                if let Ok(key) = pair[0].as_str() {
                    map.insert(key.to_vec(), pair[1].clone());
                }
            }
        }
    }
    if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
        for kid in kids {
            if let Some(kid) = deref(document, kid) {
                collect_name_tree(document, kid, map);
            }
        }
    }
}

/// 合并后的逻辑行：跨行标题的多条原始行共用一条记录。
struct LogicalHeadingLine {
    text: String,
    top: f32,
    bottom: f32,
    left: f32,
    right: f32,
    size: f32,
    raw_index: usize,
}

/// 是否像标题：编号/固定词模式，或字号大于正文但没大到封面装饰的程度。
fn heading_like(text: &str, size: f32, body_size: f32) -> bool {
    heading_level(text).is_some()
        || (body_size > 0.0 && size >= body_size * 1.12 && size < body_size * 1.8)
}

/// 同行分列版式：序号（如 `3.1`）与标题分属两栏时，按字符 x 间隙拆开并重排。
/// 只处理明显是标题的行，避免把正文里的「... 3.1」误判成章节标题。
fn normalize_column_heading(text: &str, line: &PdfTextLine, body_size: f32) -> Option<String> {
    if line.chars.len() < 3 || body_size <= 0.0 {
        return None;
    }
    if !(line.size >= body_size * 1.08 || line.bold) {
        return None;
    }
    // 词间空格远小于栏间距：按字号取下限，避免把普通空格拆成两栏。
    let gap_limit = (line.size * 0.8).max(6.0);
    let mut groups: Vec<String> = Vec::new();
    let mut group = String::new();
    let mut prev_right: Option<f32> = None;
    for ch in &line.chars {
        if let Some(right) = prev_right {
            if ch.rect.0 - right > gap_limit {
                groups.push(std::mem::take(&mut group));
            }
        }
        group.push(ch.c);
        prev_right = Some(ch.rect.2);
    }
    if !group.is_empty() {
        groups.push(group);
    }
    if groups.len() != 2 {
        return None;
    }
    let first = groups[0].trim();
    let second = groups[1].trim();
    let first_number = is_section_number(first);
    let second_number = is_section_number(second);
    if first_number == second_number {
        return None;
    }
    let (number, title) = if first_number {
        (first, second)
    } else {
        (second, first)
    };
    if title.chars().count() < 2 {
        return None;
    }
    let normalized = format!("{number} {title}");
    (normalized != text).then_some(normalized)
}

/// `1` / `1.1` / `3.2.` 这类纯序号文本。
fn is_section_number(text: &str) -> bool {
    let t = text.trim().trim_end_matches('.');
    !t.is_empty()
        && t.chars().count() <= 8
        && t.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
        && t.chars().any(|ch| ch.is_ascii_digit())
}

/// 当前行是否为上一条逻辑行的续行（跨行标题的后半段）。
fn continues_heading(
    last: &LogicalHeadingLine,
    line: &PdfTextLine,
    text: &str,
    body_size: f32,
) -> bool {
    // 自身带编号/固定词的行是另一条标题，不能并进上一条。
    if heading_level(text).is_some() || !heading_like(text, line.size, body_size) {
        return false;
    }
    if !heading_like(&last.text, last.size, body_size) {
        return false;
    }
    if last
        .text
        .trim_end()
        .chars()
        .next_back()
        .is_some_and(|ch| matches!(ch, '.' | '。' | ':' | '：' | ';' | '；' | ',' | '，'))
    {
        return false;
    }
    let gap = line.rect.1 - last.bottom;
    if gap < -2.0 || gap > last.size.max(line.size) * 0.9 + 4.0 {
        return false;
    }
    if (line.size - last.size).abs() > last.size.max(line.size) * 0.25 + 1.0 {
        return false;
    }
    // 横向有重叠才算同一段标题，避免把并排的两栏文字接在一起。
    line.rect.0 < last.right && last.left < line.rect.2
}

/// 逐行收集候选标题（页码, 行内 y, 标题, 模式层级, 字号）与文本出现次数。
/// 跨行标题先合并、同行分列的序号先归位；序号单独成行时并回标题；目录页整页跳过。
fn collect_heading_candidates(
    pages: &[PdfTextPage],
    chapters: usize,
    body_size: f32,
    toc_pages: &HashSet<usize>,
) -> (
    Vec<(usize, f32, String, Option<usize>, f32)>,
    HashMap<String, usize>,
) {
    let mut candidates: Vec<(usize, f32, String, Option<usize>, f32)> = Vec::new();
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for (page_index, page) in pages.iter().enumerate().take(chapters) {
        // 目录页上的条目标题（Introduction 等）会泄漏进目录，整页排除。
        if toc_pages.contains(&page_index) {
            continue;
        }
        let mut logical: Vec<LogicalHeadingLine> = Vec::new();
        for (line_index, line) in page.lines.iter().enumerate() {
            let raw = line.text.trim();
            if raw.is_empty() {
                continue;
            }
            let text =
                normalize_column_heading(raw, line, body_size).unwrap_or_else(|| raw.to_string());
            if let Some(last) = logical.last_mut() {
                if continues_heading(last, line, &text, body_size) {
                    last.text.push(' ');
                    last.text.push_str(&text);
                    last.top = last.top.min(line.rect.1);
                    last.bottom = last.bottom.max(line.rect.3);
                    last.left = last.left.min(line.rect.0);
                    last.right = last.right.max(line.rect.2);
                    last.size = last.size.max(line.size);
                    continue;
                }
            }
            logical.push(LogicalHeadingLine {
                text,
                top: line.rect.1,
                bottom: line.rect.3,
                left: line.rect.0,
                right: line.rect.2,
                size: line.size,
                raw_index: line_index,
            });
        }

        let mut page_hits = 0usize;
        for item in logical {
            let text = item.text.trim();
            let chars = text.chars().count();
            if chars == 0 || chars > 60 {
                continue;
            }
            // 目录页的引导点行。
            if text.contains("...") || text.contains('…') || text.contains("···") {
                continue;
            }
            let mut pattern = heading_level(text);
            if !heading_like(text, item.size, body_size) {
                continue;
            }
            // 纯页码/装饰行。
            if text
                .chars()
                .all(|ch| ch.is_ascii_digit() || matches!(ch, '-' | '–' | ' ' | '.'))
            {
                continue;
            }
            // 作者/机构等续行：逗号结尾，或数字开头且含逗号。
            if text.ends_with([',', ';', '，', '；'])
                || (text.starts_with(|ch: char| ch.is_ascii_digit()) && text.contains(','))
            {
                continue;
            }
            // 页眉残段：`Section 4.3.` 这类只有编号没有题目。
            if text.ends_with('.')
                && text
                    .trim_end_matches('.')
                    .chars()
                    .last()
                    .is_some_and(|ch| ch.is_ascii_digit())
            {
                continue;
            }
            let mut text = text.to_string();
            // 序号单独成行（`1` / `1.1` 在上、标题在下）：把序号并回标题，
            // 顺便让编号模式生效（1.1 才能按层级缩进）。
            if pattern.is_none() {
                if let Some(prev) = item.raw_index.checked_sub(1).map(|i| &page.lines[i]) {
                    let number = prev.text.trim().trim_end_matches('.');
                    // 章节首页的序号与标题之间常有较大留白，按固定上限放宽。
                    let directly_above =
                        item.top >= prev.rect.3 - 1.0 && item.top - prev.rect.3 < 40.0;
                    if is_section_number(number) && directly_above && prev.size >= body_size * 1.12
                    {
                        text = format!("{number} {text}");
                        pattern = heading_level(&text);
                    }
                }
            }
            page_hits += 1;
            *occurrences.entry(text.clone()).or_default() += 1;
            candidates.push((page_index, item.top, text, pattern, item.size));
        }
        // 候选过多说明是标题密集页，整页跳过。
        if page_hits > 8 {
            candidates.retain(|(index, _, _, _, _)| *index != page_index);
        }
    }
    (candidates, occurrences)
}

/// 找出印刷目录页：目录标题、成片的「标题 + 页码」行或引导点行。
/// 即使目录行没有可解析的页码（无法用于 `parse_printed_toc`），也要识别出来，
/// 否则目录页上的 Introduction 等条目会泄漏进自动生成的目录。
fn detect_toc_pages(pages: &[PdfTextPage], chapters: usize) -> HashSet<usize> {
    let scan_limit = chapters.min(pages.len()).min((pages.len() / 4).max(10));
    let mut toc_pages = HashSet::new();
    for pi in 0..scan_limit {
        let titled = pages[pi].lines.iter().take(3).any(|line| {
            let t = line.text.trim();
            matches!(
                t.to_ascii_lowercase().replace(' ', "").as_str(),
                "目录" | "目次" | "contents" | "tableofcontents"
            )
        });
        let entries = pages[pi]
            .lines
            .iter()
            .filter(|line| split_toc_line(&line.text).is_some())
            .count();
        let leaders = pages[pi]
            .lines
            .iter()
            .filter(|line| has_dot_leaders(&line.text))
            .count();
        let continuation =
            toc_pages.contains(&pi.wrapping_sub(1)) && (entries >= 2 || leaders >= 1);
        if titled || entries >= 4 || leaders >= 2 || continuation {
            toc_pages.insert(pi);
        }
    }
    toc_pages
}

/// 无内嵌书签时的兜底：从文字层识别章节标题，生成目录条目。
/// 依据：标题模式（第X章 / Chapter N / 编号 3.2 / 前言摘要等）或明显大于正文的字号；
/// 过滤目录页、页眉（同一行文本高频重复）与封面装饰；跨行标题合并、同行分列序号归位。
/// 识别到的标题少于 3 个时返回空列表。
pub fn detect_outline(path: &Path, chapters: usize) -> Vec<TocEntry> {
    let pages = match all_pages_layout(path) {
        Ok(pages) => pages,
        Err(_) => return Vec::new(),
    };
    if pages.len() < 3 {
        return Vec::new();
    }
    let toc_pages = detect_toc_pages(&pages, chapters);
    // 优先解析书中印刷的目录页（最准），失败再退回字号/模式启发式。
    let printed = parse_printed_toc(&pages, chapters, &toc_pages);
    if printed.len() >= 3 {
        return printed;
    }
    // 正文字号：按字符数加权的众数；目录页字号不能代表正文。
    let mut weights: HashMap<i32, usize> = HashMap::new();
    for (page_index, page) in pages.iter().enumerate() {
        if toc_pages.contains(&page_index) {
            continue;
        }
        for line in &page.lines {
            if line.size > 0.0 {
                *weights.entry((line.size * 2.0).round() as i32).or_default() += line.chars.len();
            }
        }
    }
    let body_size = weights
        .iter()
        .max_by_key(|(_, weight)| **weight)
        .map(|(size, _)| *size as f32 / 2.0)
        .unwrap_or(10.0);

    // 逐行收集候选标题（页码, 行内 y, 标题, 模式层级, 字号）。
    let (mut candidates, occurrences) =
        collect_heading_candidates(&pages, chapters, body_size, &toc_pages);
    // 数字开头的长行是正文编号列表/脚注，不是标题。
    candidates.retain(|(_, _, text, _, _)| {
        !(text.starts_with(|ch: char| ch.is_ascii_digit()) && text.chars().count() > 48)
    });
    // 页眉/页脚：同一文本跨页高频重复。
    let repeat_limit = (pages.len() / 4).max(3);
    candidates.retain(|(_, _, text, _, _)| occurrences[text] <= repeat_limit);
    // 首个模式标题之前的纯字号候选多是封面/扉页装饰，丢弃。
    if let Some(first_pattern) = candidates
        .iter()
        .position(|(_, _, _, pattern, _)| pattern.is_some())
    {
        let first_page = candidates[first_pattern].0;
        candidates.retain(|(page, _, _, pattern, _)| pattern.is_some() || *page >= first_page);
    }
    if candidates.len() < 3 {
        return Vec::new();
    }
    candidates.sort_by_key(|(page, y, _, _, _)| (*page, (y * 10.0).round() as i64));
    // 同一标题只保留首次出现（页眉续排、目录页重复）。
    let mut seen: HashSet<String> = HashSet::new();
    candidates.retain(|(_, _, text, _, _)| seen.insert(text.clone()));

    // 无模式层级的按字号分档（大→小映射到 1→3）。
    let mut sizes: Vec<f32> = candidates
        .iter()
        .filter(|(_, _, _, pattern, _)| pattern.is_none())
        .map(|(_, _, _, _, size)| *size)
        .collect();
    sizes.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
    sizes.dedup_by(|a, b| (*a - *b).abs() < 0.6);

    let mut entries: Vec<TocEntry> = Vec::new();
    for (page, _, text, pattern, size) in candidates {
        if matches!(text.as_str(), "目录" | "Contents" | "CONTENTS" | "目 录") {
            continue;
        }
        let level = pattern.unwrap_or_else(|| {
            sizes
                .iter()
                .position(|candidate| (candidate - size).abs() < 0.6)
                .map_or(1, |rank| rank + 1)
                .min(3)
        });
        // 同一页同一标题只保留一次；连续重复（跨页续排）也去掉。
        if entries
            .last()
            .is_some_and(|last| last.chapter == page && last.title == text)
        {
            continue;
        }
        entries.push(TocEntry {
            title: text,
            chapter: page,
            level: level.min(3),
        });
    }
    entries
}

/// 解析书中印刷的目录页：逐行取「标题 + 尾页码」，再用正文标题首次出现页
/// 校准印刷页码与 PDF 页码的偏移。找不到目录页或匹配不上时返回空。
fn parse_printed_toc(
    pages: &[PdfTextPage],
    chapters: usize,
    toc_pages: &HashSet<usize>,
) -> Vec<TocEntry> {
    if toc_pages.is_empty() {
        return Vec::new();
    }
    let mut indices: Vec<usize> = toc_pages.iter().copied().collect();
    indices.sort_unstable();
    let mut entries: Vec<(String, usize)> = Vec::new();
    for &pi in &indices {
        for line in &pages[pi].lines {
            if let Some((title, printed)) = split_toc_line(&line.text) {
                entries.push((title, printed));
            }
        }
    }
    if entries.len() < 3 {
        return Vec::new();
    }
    // 正文标题 → 首次出现页（用于校准页码偏移）。
    let last_toc_page = *indices.last().unwrap();
    let mut first_page: HashMap<String, usize> = HashMap::new();
    for pi in (last_toc_page + 1)..chapters.min(pages.len()) {
        for line in &pages[pi].lines {
            let norm = normalize_title(&line.text);
            if norm.chars().count() >= 3 {
                first_page.entry(norm).or_insert(pi);
            }
        }
    }
    let mut offsets: Vec<i64> = Vec::new();
    let mut matched: Vec<Option<usize>> = Vec::with_capacity(entries.len());
    for (title, printed) in &entries {
        match first_page.get(&normalize_title(title)).copied() {
            Some(pi) => {
                offsets.push(pi as i64 - *printed as i64);
                matched.push(Some(pi));
            }
            None => matched.push(None),
        }
    }
    if offsets.is_empty() {
        return Vec::new();
    }
    offsets.sort();
    let offset = offsets[offsets.len() / 2];
    let mut out: Vec<TocEntry> = Vec::new();
    for ((title, printed), hit) in entries.into_iter().zip(matched) {
        let chapter =
            hit.unwrap_or_else(|| (printed as i64 + offset).clamp(0, chapters as i64 - 1) as usize);
        if out
            .last()
            .is_some_and(|last| last.chapter == chapter && last.title == title)
        {
            continue;
        }
        let level = heading_level(&title).unwrap_or(1).min(3);
        out.push(TocEntry {
            title,
            chapter,
            level,
        });
    }
    out
}

/// 目录条目的引导点：标题后紧跟至少 3 个句点/中点；正文中的省略号不算。
fn has_dot_leaders(text: &str) -> bool {
    let t = text.trim();
    let head = t.trim_end_matches(['.', '·', '…', ' ']);
    head.chars().count() >= 2 && t.chars().count() >= head.chars().count() + 3
}

/// 拆目录行：去掉引导点后取「标题 + 尾页码」。行尾没有 1..=999 的数字则不是目录行。
fn split_toc_line(text: &str) -> Option<(String, usize)> {
    let t = text.trim();
    if t.is_empty() || t.chars().count() > 80 {
        return None;
    }
    let digits: String = t
        .chars()
        .rev()
        .take_while(|ch| ch.is_ascii_digit())
        .collect::<Vec<char>>()
        .iter()
        .rev()
        .collect();
    if digits.is_empty() || digits.len() > 4 {
        return None;
    }
    let printed: usize = digits.parse().ok()?;
    if !(1..=999).contains(&printed) {
        return None;
    }
    let head = t[..t.len() - digits.len()].trim_end();
    let head = head.trim_end_matches(['.', '·', '…', '。', ' ']);
    let title = head.trim().to_string();
    if title.chars().count() < 2 || title.chars().all(|ch| ch.is_ascii_digit() || ch == '.') {
        return None;
    }
    Some((title, printed))
}

/// 标题归一化（匹配用）：只留字母数字与 CJK，忽略大小写与标点空格。
fn normalize_title(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

/// 标题模式识别：返回层级（1 顶级），无法识别返回 `None`。
fn heading_level(text: &str) -> Option<usize> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    for (prefix, level) in [
        ("chapter ", 1usize),
        ("part ", 1),
        ("appendix ", 1),
        ("section ", 2),
        ("subsection ", 3),
    ] {
        if lower.starts_with(prefix) {
            return Some(level);
        }
    }
    let normalized = t
        .trim_end_matches(['.', '。', ':', '：', ' '])
        .to_ascii_lowercase();
    if [
        "abstract",
        "references",
        "bibliography",
        "acknowledgments",
        "acknowledgements",
        "preface",
        "foreword",
        "introduction",
        "conclusion",
        "index",
        "前言",
        "序言",
        "序",
        "引言",
        "导论",
        "导言",
        "摘要",
        "结论",
        "结语",
        "后记",
        "致谢",
        "参考文献",
        "附录",
        "索引",
        "版权",
        "版权页",
    ]
    .contains(&normalized.as_str())
        || normalized.starts_with("appendix ")
        || normalized.starts_with("附录 ")
        || normalized.starts_with("附录　")
    {
        return Some(1);
    }
    if let Some(rest) = t.strip_prefix('第') {
        let rest = rest.trim_start();
        let head_end = rest
            .char_indices()
            .take_while(|(_, ch)| {
                ch.is_ascii_digit() || "一二三四五六七八九十百零〇两".contains(*ch)
            })
            .last()
            .map_or(0, |(index, ch)| index + ch.len_utf8());
        let after = rest[head_end..].trim_start();
        if head_end > 0 {
            if after.starts_with('章')
                || after.starts_with('篇')
                || after.starts_with("部分")
                || after.starts_with('讲')
                || after.starts_with('部')
            {
                return Some(1);
            }
            if after.starts_with('节') || after.starts_with("小节") {
                return Some(2);
            }
        }
    }
    // 编号标题：`3 Introduction`、`3. Process Models`、`2.3 Methods`、`1、绪论`。
    let leading: String = t
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    if leading.starts_with(|ch: char| ch.is_ascii_digit()) {
        let number: i32 = leading.split('.').next()?.parse().ok()?;
        // 数字开头且含逗号的多是作者/机构署名行，不是编号标题。
        if number <= 999 && !t.contains(',') && !t.contains('，') {
            // 尾部句点属于编号本身（`3.`），层级按数字间的点号计。
            let body = leading.trim_end_matches('.');
            if let Some(next) = t[leading.len()..].chars().next() {
                if next.is_whitespace()
                    || next == '、'
                    || next == '.'
                    || next == '　'
                    || (next.is_alphabetic() && next.is_ascii_uppercase())
                    || !next.is_ascii()
                {
                    return Some(body.matches('.').count() + 1);
                }
            }
        }
    }
    None
}

/// 解码 PDF 字符串：带 UTF-16 BOM 的按 UTF-16 解，其余按 UTF-8 有损解码。
fn decode_pdf_string(bytes: &[u8]) -> String {
    fn utf16(bytes: &[u8], little: bool) -> String {
        let units: Vec<u16> = bytes
            .chunks(2)
            .filter_map(|pair| match pair {
                &[high, low] => Some(if little {
                    (low as u16) << 8 | high as u16
                } else {
                    (high as u16) << 8 | low as u16
                }),
                _ => None,
            })
            .collect();
        String::from_utf16_lossy(&units)
    }
    let decoded = if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        utf16(&bytes[2..], false)
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        utf16(&bytes[2..], true)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    decoded.trim_matches('\0').trim().to_string()
}

/// 每章对应一页；页文本取自文本层对应分段（扫描页为空，界面显示渲染图）。
fn page_chapters(text: &str, pages: usize) -> Vec<Chapter> {
    let mut parts: Vec<&str> = text.split('\u{c}').collect();
    // mutool 在最后一页后也输出分页符，末尾会多出一个空段。
    if parts.len() == pages + 1 && parts.last().is_some_and(|part| part.trim().is_empty()) {
        parts.pop();
    }
    (0..pages)
        .map(|index| Chapter {
            title: format!("第 {} 页", index + 1),
            text: parts
                .get(index)
                .map(|part| part.trim())
                .unwrap_or("")
                .to_string(),
            spans: Vec::new(),
            links: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// 读取 PDF 的正文页面尺寸（点），用于首帧排版和渲染分辨率计算。
///
/// 不能直接用首页或 `mutool info` 的 MediaBox：
/// - 封面、插图页的尺寸常与正文不同；
/// - 很多书设置了 CropBox（实际显示区域），比 MediaBox 小。
///
/// 这里用 `mutool pages` 取每页的 CropBox（缺失时用 MediaBox），按页数最多的
/// 尺寸作为整本书的代表尺寸，并处理 `/Rotate` 带来的宽高互换。
pub fn page_size(path: &Path) -> Option<(f32, f32)> {
    common_page_size(&page_sizes(path)?)
}

/// 每一页的实际尺寸（点，宽×高），顺序与页码一致。
///
/// 取值规则与 `page_size` 相同：优先 CropBox（缺省 MediaBox），并考虑 `/Rotate`。
/// 同一本书里封面与正文尺寸常常不同，逐页尺寸才能让每页首帧就有正确的版面。
pub fn page_sizes(path: &Path) -> Option<Vec<(f32, f32)>> {
    let output = std::process::Command::new("mutool")
        .arg("pages")
        .arg(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sizes = Vec::new();
    let mut media = None;
    let mut crop = None;
    let mut rotate = 0;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("<MediaBox") {
            media = parse_box(rest);
        } else if let Some(rest) = line.strip_prefix("<CropBox") {
            crop = parse_box(rest);
        } else if let Some(rest) = line.strip_prefix("<Rotate") {
            rotate = parse_rotate(rest).unwrap_or(0);
        } else if line.starts_with("</page>") {
            let mut size = crop.or(media);
            if rotate.rem_euclid(180) == 90 {
                size = size.map(|(width, height)| (height, width));
            }
            if let Some((width, height)) = size {
                sizes.push((width, height));
            }
            media = None;
            crop = None;
            rotate = 0;
        }
    }
    (!sizes.is_empty()).then_some(sizes)
}

/// 出现次数最多的页面尺寸：正文页通常占多数，用它算渲染分辨率最稳。
pub fn common_page_size(sizes: &[(f32, f32)]) -> Option<(f32, f32)> {
    let mut counts: HashMap<(i64, i64), (usize, f32, f32)> = HashMap::new();
    for &(width, height) in sizes {
        let key = (width.round() as i64, height.round() as i64);
        let entry = counts.entry(key).or_insert((0, width, height));
        entry.0 += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(_, (pages, _, _))| *pages)
        .map(|(_, (_, width, height))| (width, height))
}

/// 解析 `<MediaBox l="0" b="0" r="612" t="792" />` 这类行，返回宽高。
fn parse_box(text: &str) -> Option<(f32, f32)> {
    let (mut l, mut b, mut r, mut t) = (None, None, None, None);
    for part in text.split_whitespace() {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let parsed: f32 = value.trim_matches('"').parse().ok()?;
        match key {
            "l" => l = Some(parsed),
            "b" => b = Some(parsed),
            "r" => r = Some(parsed),
            "t" => t = Some(parsed),
            _ => {}
        }
    }
    let width = (r? - l?).abs();
    let height = (t? - b?).abs();
    (width > 0.0 && height > 0.0).then_some((width, height))
}

/// 解析 `<Rotate v="90" />`，返回归一化到 0/90/180/270 的角度。
fn parse_rotate(text: &str) -> Option<i32> {
    let value = text.split("v=").nth(1)?;
    let angle: i32 = value
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .next()?
        .parse()
        .ok()?;
    Some(angle.rem_euclid(360))
}

/// 用 `mutool info` 读取 PDF 总页数。
pub fn page_count(path: &Path) -> Result<usize, String> {
    let output = std::process::Command::new("mutool")
        .arg("info")
        .arg(path)
        .output()
        .map_err(|error| format!("mutool 不可用：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.lines().next().unwrap_or("未知错误");
        return Err(format!("mutool 读取页数失败：{reason}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("Pages:") {
            if let Ok(pages) = rest.trim().parse() {
                return Ok(pages);
            }
        }
    }
    Err("mutool 输出中没有页数".to_string())
}

/// 渲染一页为 PNG（1 起始页码），优先读取落盘缓存。
/// `cache_dir` 通常为 `<库根>/.sepiola/pdf_render`，按文件身份（路径+大小+修改时间）
/// 哈希分目录，同一本书换 dpi 会各自缓存一份。
pub fn render_page_png(
    path: &Path,
    page: usize,
    dpi: u32,
    cache_dir: &Path,
) -> Result<Vec<u8>, String> {
    let cached = cache_file(path, page, dpi, cache_dir);
    if let Ok(bytes) = std::fs::read(&cached) {
        return Ok(bytes);
    }
    // 临时文件保留 .png 扩展名，mutool 靠扩展名判断输出格式。
    let tmp = cached.with_extension(format!("tmp{}.png", std::process::id()));
    if let Some(parent) = cached.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建缓存目录失败：{error}"))?;
    }
    let output = std::process::Command::new("mutool")
        .args(["draw", "-q", "-r", &dpi.to_string(), "-o"])
        .arg(&tmp)
        .arg(path)
        .arg(page.to_string())
        .output()
        .map_err(|error| format!("mutool 不可用：{error}"))?;
    // mutool 会对一些可忽略的问题（如 ICC 缺失）在 stderr 告警并返回非零，
    // 只要渲染出了非空的图片文件就视为成功。
    let rendered = std::fs::metadata(&tmp).map(|meta| meta.len() > 0).unwrap_or(false);
    if !rendered {
        std::fs::remove_file(&tmp).ok();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr
            .lines()
            .find(|line| !line.starts_with("warning:"))
            .unwrap_or("未知错误");
        return Err(format!("渲染第 {page} 页失败：{reason}"));
    }
    std::fs::rename(&tmp, &cached).map_err(|error| format!("写入渲染缓存失败：{error}"))?;
    std::fs::read(&cached).map_err(|error| format!("读取渲染缓存失败：{error}"))
}

/// 渲染缓存的落盘路径：`<cache_dir>/<文件身份哈希>/p<页>-r<dpi>.png`。
fn cache_file(path: &Path, page: usize, dpi: u32, cache_dir: &Path) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    if let Ok(canonical) = path.canonicalize() {
        canonical.hash(&mut hasher);
    } else {
        path.hash(&mut hasher);
    }
    if let Ok(metadata) = std::fs::metadata(path) {
        metadata.len().hash(&mut hasher);
        if let Ok(modified) = metadata.modified() {
            if let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH) {
                duration.as_nanos().hash(&mut hasher);
            }
        }
    }
    cache_dir
        .join(format!("{:016x}", hasher.finish()))
        .join(format!("p{page}-r{dpi}.png"))
}

/// 一页的文字层布局：坐标系为页面点（1/72 英寸），原点左上、y 向下。
/// 用于在页面位图之上叠加透明文字层，做到「保留版式 + 文字可选中」。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PdfTextPage {
    pub width: f32,
    pub height: f32,
    pub lines: Vec<PdfTextLine>,
}

/// 同一基线上的一行文字。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PdfTextLine {
    /// 行包围盒 (x0, y0, x1, y1)，页面点。
    pub rect: (f32, f32, f32, f32),
    pub chars: Vec<PdfChar>,
    /// 行文本（由字符拼接，标题识别用）。
    pub text: String,
    /// 行内最大字号（点）。
    pub size: f32,
    /// 行内是否出现粗体字体。
    pub bold: bool,
}

/// 单个字符及其版面矩形。
#[derive(Clone, Debug, PartialEq)]
pub struct PdfChar {
    pub c: char,
    pub rect: (f32, f32, f32, f32),
}

/// 用 `mutool draw -F stext` 取一页的字符级版面。
pub fn page_text_layout(path: &Path, page: usize) -> Result<PdfTextPage, String> {
    // 临时文件名带上路径哈希：多本书的渲染线程可能同时取同一页码。
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    let tmp = std::env::temp_dir().join(format!(
        "sepiola-stext-{}-{}-{}.xml",
        std::process::id(),
        hasher.finish(),
        page
    ));
    let output = std::process::Command::new("mutool")
        .args(["draw", "-F", "stext", "-q", "-o"])
        .arg(&tmp)
        .arg(path)
        .arg(page.to_string())
        .output()
        .map_err(|error| format!("mutool 不可用：{error}"))?;
    let xml = std::fs::read_to_string(&tmp).unwrap_or_default();
    std::fs::remove_file(&tmp).ok();
    if xml.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.lines().next().unwrap_or("无输出");
        return Err(format!("读取第 {page} 页版面失败：{reason}"));
    }
    parse_stext(&xml)
}

/// 解析 stext XML（可含多个 `<page>`）：每页的尺寸与 `<line>` / `<char>` 坐标、字号、粗体。
pub fn parse_stext_pages(xml: &str) -> Result<Vec<PdfTextPage>, String> {
    let mut pages: Vec<PdfTextPage> = Vec::new();
    let mut page = PdfTextPage::default();
    let mut current: Option<PdfTextLine> = None;
    let mut font_size = 0.0f32;
    let mut font_bold = false;
    let mut pos = 0;
    while let Some(offset) = xml[pos..].find('<') {
        let start = pos + offset;
        let Some(close) = xml[start..].find('>') else {
            break;
        };
        let end = start + close + 1;
        let tag = &xml[start..end];
        if tag.starts_with("<page") {
            if let Some(line) = current.take() {
                push_line(&mut page, line);
            }
            if !page.lines.is_empty() || page.width > 0.0 {
                pages.push(std::mem::take(&mut page));
            }
            page.width = attr(tag, "width")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0.0);
            page.height = attr(tag, "height")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0.0);
        } else if tag.starts_with("<font") {
            font_size = attr(tag, "size")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0.0);
            font_bold = attr(tag, "face").is_some_and(|face| {
                let face = face.to_ascii_lowercase();
                face.contains("bold") || face.contains("heavy") || face.contains("black")
            });
        } else if tag.starts_with("<line") {
            if let Some(line) = current.take() {
                push_line(&mut page, line);
            }
            current = Some(PdfTextLine::default());
        } else if tag.starts_with("<char") {
            if let Some(line) = current.as_mut() {
                if let (Some(c), Some(quad)) = (attr(tag, "c"), attr(tag, "quad")) {
                    if let (Some(c), Some(rect)) = (decode_entity(c), quad_rect(quad)) {
                        line.chars.push(PdfChar { c, rect });
                        line.size = line.size.max(font_size);
                        line.bold |= font_bold;
                    }
                }
            }
        }
        pos = end;
    }
    if let Some(line) = current.take() {
        push_line(&mut page, line);
    }
    if !page.lines.is_empty() || page.width > 0.0 {
        pages.push(page);
    }
    Ok(pages)
}

/// 解析单页 stext XML（取第一页）。
pub fn parse_stext(xml: &str) -> Result<PdfTextPage, String> {
    let pages = parse_stext_pages(xml)?;
    pages
        .into_iter()
        .next()
        .ok_or_else(|| "stext 中没有页面".to_string())
}

/// 一次性导出全部页面的文字层版面（单次 mutool 调用，供标题识别）。
pub fn all_pages_layout(path: &Path) -> Result<Vec<PdfTextPage>, String> {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    let tmp = std::env::temp_dir().join(format!(
        "sepiola-stext-all-{}-{}.xml",
        std::process::id(),
        hasher.finish()
    ));
    let output = std::process::Command::new("mutool")
        .args(["draw", "-F", "stext", "-q", "-o"])
        .arg(&tmp)
        .arg(path)
        .output()
        .map_err(|error| format!("mutool 不可用：{error}"))?;
    let xml = std::fs::read_to_string(&tmp).unwrap_or_default();
    std::fs::remove_file(&tmp).ok();
    if xml.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason = stderr.lines().next().unwrap_or("无输出");
        return Err(format!("读取文字层失败：{reason}"));
    }
    parse_stext_pages(&xml)
}

fn push_line(page: &mut PdfTextPage, mut line: PdfTextLine) {
    if line.chars.is_empty() {
        return;
    }
    let mut rect = (
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    );
    for PdfChar { rect: char_rect, .. } in &line.chars {
        rect.0 = rect.0.min(char_rect.0);
        rect.1 = rect.1.min(char_rect.1);
        rect.2 = rect.2.max(char_rect.2);
        rect.3 = rect.3.max(char_rect.3);
    }
    line.rect = rect;
    line.text = line.chars.iter().map(|character| character.c).collect();
    page.lines.push(line);
}

/// 取标签里的属性值：`<char c="x" quad="...">`。
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let key = format!(" {name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = start + tag[start..].find('"')?;
    Some(&tag[start..end])
}

/// stext 的 quad 是四个角点：左上、右上、左下、右下。
fn quad_rect(quad: &str) -> Option<(f32, f32, f32, f32)> {
    let mut values = quad.split_whitespace().filter_map(|v| v.parse::<f32>().ok());
    let points: Vec<f32> = values.by_ref().take(8).collect();
    if points.len() < 8 {
        return None;
    }
    let xs = [points[0], points[2], points[4], points[6]];
    let ys = [points[1], points[3], points[5], points[7]];
    let x0 = xs.iter().copied().fold(f32::INFINITY, f32::min);
    let x1 = xs.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let y0 = ys.iter().copied().fold(f32::INFINITY, f32::min);
    let y1 = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    Some((x0, y0, x1, y1))
}

/// 解析 XML 字符实体（`&#x4e09;`、`&amp;` 等）。
fn decode_entity(value: &str) -> Option<char> {
    if let Some(rest) = value
        .strip_prefix("&#x")
        .or_else(|| value.strip_prefix("&#X"))
    {
        return u32::from_str_radix(rest.trim_end_matches(';'), 16)
            .ok()
            .and_then(char::from_u32);
    }
    if let Some(rest) = value.strip_prefix("&#") {
        return rest
            .trim_end_matches(';')
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32);
    }
    match value {
        "&amp;" => Some('&'),
        "&lt;" => Some('<'),
        "&gt;" => Some('>'),
        "&quot;" => Some('"'),
        "&apos;" => Some('\''),
        other => other.chars().next(),
    }
}

fn chunk(text: &str) -> Vec<Chapter> {
    let mut chapters = Vec::new();
    let mut buffer = String::new();
    for line in text.lines() {
        buffer.push_str(line);
        buffer.push('\n');
        if buffer.chars().count() >= CHUNK_CHARS {
            push(&mut chapters, &mut buffer);
        }
    }
    if !buffer.trim().is_empty() {
        push(&mut chapters, &mut buffer);
    }
    chapters
}

fn push(chapters: &mut Vec<Chapter>, buffer: &mut String) {
    let text = buffer.trim();
    if text.is_empty() {
        buffer.clear();
        return;
    }
    chapters.push(Chapter {
        title: format!("第 {} 部分", chapters.len() + 1),
        text: text.to_string(),
        spans: Vec::new(),
        links: Vec::new(),
        images: Vec::new(),
    });
    buffer.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 三页 PDF，书签：Chapter 1（第 1 页）→ 子条目「第 1.1 节」（UTF-16BE，第 2 页）
    /// → Chapter 2（命名目标，第 3 页）。
    fn build_outline_test_pdf() -> Vec<u8> {
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /Outlines 10 0 R /Names 14 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_string(),
            "<< /Dummy true >>".to_string(),
            "<< /Dummy true >>".to_string(),
            "<< /Dummy true >>".to_string(),
            "<< /Dummy true >>".to_string(),
            "<< /Type /Outlines /First 11 0 R /Last 13 0 R >>".to_string(),
            "<< /Title (Chapter 1) /Dest [3 0 R /XYZ null null null] /Parent 10 0 R /First 12 0 R /Next 13 0 R >>".to_string(),
            "<< /Title <FEFF7B2C00200031002E003100208282> /Dest [4 0 R /XYZ null null null] /Parent 11 0 R >>".to_string(),
            "<< /Title (Chapter 2) /Dest (ch2) /Parent 10 0 R /Prev 11 0 R >>".to_string(),
            "<< /Dests 15 0 R >>".to_string(),
            "<< /Names [(ch2) [5 0 R /XYZ null null null]] >>".to_string(),
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref_pos = pdf.len();
        pdf.push_str("xref\n0 16\n0000000000 65535 f \n");
        for offset in offsets {
            pdf.push_str(&format!("{offset:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size 16 /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n"
        ));
        pdf.into_bytes()
    }

    #[test]
    fn extracts_outline_with_levels_utf16_and_named_dests() {
        let dir = std::env::temp_dir().join(format!(
            "sepiola-pdf-outline-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("outline.pdf");
        std::fs::write(&path, build_outline_test_pdf()).expect("write");
        let entries = extract_outline(&path, 3);
        assert_eq!(
            entries,
            vec![
                TocEntry {
                    title: "Chapter 1".into(),
                    chapter: 0,
                    level: 1
                },
                TocEntry {
                    title: "第 1.1 节".into(),
                    chapter: 1,
                    level: 2
                },
                TocEntry {
                    title: "Chapter 2".into(),
                    chapter: 2,
                    level: 1
                },
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn outline_skips_entries_without_valid_destination() {
        // 目标页越界或损坏的条目应被跳过，而不是让整个目录提取失败。
        let dir = std::env::temp_dir().join(format!(
            "sepiola-pdf-outline-bad-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("book.pdf");
        std::fs::write(&path, crate::book::build_test_pdf(&["No outline"])).expect("write");
        assert!(extract_outline(&path, 1).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn splits_printed_toc_lines() {
        assert_eq!(
            split_toc_line("4.3 Query Optimizer .......... 55"),
            Some(("4.3 Query Optimizer".to_string(), 55))
        );
        assert_eq!(
            split_toc_line("第三章 存储系统 12"),
            Some(("第三章 存储系统".to_string(), 12))
        );
        assert_eq!(split_toc_line("索引……801"), Some(("索引".to_string(), 801)));
        assert_eq!(split_toc_line("这是普通正文句子"), None);
        assert_eq!(split_toc_line("Volume 1 Issue 2, 2007"), None);
        assert_eq!(split_toc_line("17"), None);
        assert!(has_dot_leaders("Introduction......"));
        assert!(!has_dot_leaders("Wait... what happened next"));
    }

    #[test]
    fn detects_heading_levels() {
        assert_eq!(heading_level("Chapter 5: Storage"), Some(1));
        assert_eq!(heading_level("第三章 存储系统"), Some(1));
        assert_eq!(heading_level("第三节 索引"), Some(2));
        assert_eq!(heading_level("1 Introduction"), Some(1));
        assert_eq!(heading_level("2.3 查询优化"), Some(2));
        assert_eq!(heading_level("3.2.1 Buffer"), Some(3));
        assert_eq!(heading_level("Abstract"), Some(1));
        assert_eq!(heading_level("参考文献"), Some(1));
        assert_eq!(heading_level("这是普通的正文句子，不是标题。"), None);
        assert_eq!(heading_level("2 Massachusetts Institute, USA"), None);
    }

    fn stext_line(text: &str, size: f32, rect: (f32, f32, f32, f32)) -> PdfTextLine {
        PdfTextLine {
            rect,
            chars: text.chars().map(|c| PdfChar { c, rect }).collect(),
            text: text.to_string(),
            size,
            bold: false,
        }
    }

    #[test]
    fn merges_number_line_into_heading() {
        let page = PdfTextPage {
            width: 414.0,
            height: 639.0,
            lines: vec![
                stext_line("2", 18.0, (200.0, 83.0, 215.0, 103.0)),
                stext_line("Process Models", 14.0, (53.0, 127.0, 361.0, 141.0)),
                stext_line("1.1", 12.0, (40.0, 180.0, 57.0, 191.0)),
                stext_line("Relational Systems", 12.0, (70.0, 200.0, 300.0, 211.0)),
                stext_line("Body text sized line.", 10.0, (40.0, 300.0, 374.0, 310.0)),
            ],
        };
        let pages = vec![page.clone(), page.clone(), page.clone()];
        let (candidates, occurrences) =
            collect_heading_candidates(&pages, 3, 10.0, &HashSet::new());
        let first_page: Vec<(String, Option<usize>)> = candidates
            .into_iter()
            .filter(|(p, _, _, _, _)| *p == 0)
            .map(|(_, _, t, pat, _)| (t, pat))
            .collect();
        // 序号行单独不成候选；标题并回序号后由编号给出层级。
        assert!(first_page.contains(&("2 Process Models".to_string(), Some(1))));
        assert!(first_page.contains(&("1.1 Relational Systems".to_string(), Some(2))));
        assert!(!first_page
            .iter()
            .any(|(t, _)| t == "Process Models" || t == "2"));
        assert!(occurrences.contains_key("2 Process Models"));
    }

    #[test]
    fn skips_candidates_on_printed_toc_pages() {
        let toc = PdfTextPage {
            width: 414.0,
            height: 639.0,
            lines: vec![
                stext_line("Contents", 18.0, (50.0, 40.0, 130.0, 62.0)),
                // 无页码的目录条目：印刷目录解析不到它，但不能泄漏成正文标题。
                stext_line("Introduction", 14.0, (50.0, 80.0, 170.0, 96.0)),
                stext_line("Chapter 1 .......... 3", 11.0, (50.0, 110.0, 300.0, 122.0)),
            ],
        };
        let body = PdfTextPage {
            width: 414.0,
            height: 639.0,
            lines: vec![
                stext_line("Chapter 1 Storage", 16.0, (50.0, 80.0, 260.0, 100.0)),
                stext_line("1.1 Overview", 14.0, (70.0, 120.0, 220.0, 134.0)),
                stext_line("Body text sized line.", 10.0, (40.0, 200.0, 360.0, 210.0)),
            ],
        };
        let pages = vec![toc, body.clone(), body];
        let toc_pages = detect_toc_pages(&pages, 3);
        assert!(toc_pages.contains(&0));
        let (candidates, _) = collect_heading_candidates(&pages, 3, 10.0, &toc_pages);
        assert!(!candidates
            .iter()
            .any(|(_, _, text, _, _)| text == "Introduction"));
        assert!(!candidates.iter().any(|(page, _, _, _, _)| *page == 0));
        assert!(candidates
            .iter()
            .any(|(_, _, text, _, _)| text == "Chapter 1 Storage"));
    }

    #[test]
    fn merges_wrapped_heading_lines() {
        let page = PdfTextPage {
            width: 414.0,
            height: 639.0,
            lines: vec![
                stext_line("3.2 Crash", 14.0, (50.0, 80.0, 160.0, 95.0)),
                stext_line("and Recovery", 14.0, (50.0, 98.0, 190.0, 113.0)),
                stext_line("Body text sized line.", 10.0, (50.0, 200.0, 360.0, 210.0)),
            ],
        };
        let pages = vec![page.clone(), page.clone(), page];
        let (candidates, _) = collect_heading_candidates(&pages, 3, 10.0, &HashSet::new());
        assert!(candidates.iter().any(|(page, _, text, pattern, _)| {
            *page == 0 && text == "3.2 Crash and Recovery" && *pattern == Some(2)
        }));
        assert!(!candidates
            .iter()
            .any(|(_, _, text, _, _)| text == "and Recovery"));
    }

    fn grouped_chars(groups: &[(&str, (f32, f32, f32, f32))]) -> Vec<PdfChar> {
        groups
            .iter()
            .flat_map(|(text, rect)| {
                text.chars()
                    .map(move |c| PdfChar { c, rect: *rect })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn normalizes_number_column_on_same_row() {
        let mut title_right = stext_line("Shared Memory3.1", 14.0, (50.0, 80.0, 320.0, 94.0));
        title_right.chars = grouped_chars(&[
            ("Shared Memory", (50.0, 80.0, 170.0, 94.0)),
            ("3.1", (300.0, 80.0, 320.0, 94.0)),
        ]);
        let mut title_left = stext_line("3.1Shared Memory", 14.0, (40.0, 140.0, 260.0, 154.0));
        title_left.chars = grouped_chars(&[
            ("3.1", (40.0, 140.0, 60.0, 154.0)),
            ("Shared Memory", (200.0, 140.0, 260.0, 154.0)),
        ]);
        let mut body = stext_line("Results3.1", 10.0, (50.0, 220.0, 160.0, 230.0));
        body.chars = grouped_chars(&[
            ("Results", (50.0, 220.0, 110.0, 230.0)),
            ("3.1", (140.0, 220.0, 160.0, 230.0)),
        ]);
        assert_eq!(
            normalize_column_heading("Shared Memory3.1", &title_right, 10.0),
            Some("3.1 Shared Memory".to_string())
        );
        assert_eq!(
            normalize_column_heading("3.1Shared Memory", &title_left, 10.0),
            Some("3.1 Shared Memory".to_string())
        );
        assert_eq!(normalize_column_heading("Results3.1", &body, 10.0), None);

        let page = PdfTextPage {
            width: 414.0,
            height: 639.0,
            lines: vec![
                title_right,
                title_left,
                stext_line("Body text sized line.", 10.0, (50.0, 300.0, 360.0, 310.0)),
            ],
        };
        let pages = vec![page.clone(), page.clone(), page];
        let (candidates, _) = collect_heading_candidates(&pages, 3, 10.0, &HashSet::new());
        assert_eq!(
            candidates
                .iter()
                .filter(
                    |(_, _, text, pattern, _)| text == "3.1 Shared Memory" && *pattern == Some(2)
                )
                .count(),
            6
        );
    }

    #[test]
    fn decodes_pdf_strings() {
        assert_eq!(decode_pdf_string(b"Chapter 1"), "Chapter 1");
        assert_eq!(
            decode_pdf_string(&[0xFE, 0xFF, 0x7B, 0x2C, 0x82, 0x82]),
            "第节"
        );
        assert_eq!(
            decode_pdf_string(&[0xFF, 0xFE, 0x2C, 0x7B, 0x82, 0x82]),
            "第节"
        );
        assert_eq!(decode_pdf_string(b"  spaced  "), "spaced");
    }

    #[test]
    fn aligns_pages_on_form_feed() {
        let chapters = page_chapters("第一页内容\n\u{c}第二页内容", 2);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "第 1 页");
        assert_eq!(chapters[1].text, "第二页内容");
    }

    #[test]
    fn drops_trailing_empty_separator() {
        let chapters = page_chapters("第一页\n\u{c}第二页\u{c}", 2);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[1].text, "第二页");
    }

    #[test]
    fn pads_missing_page_text() {
        let chapters = page_chapters("只有一页文本", 3);
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0].text, "只有一页文本");
        assert_eq!(chapters[2].text, "");
    }

    #[test]
    fn opens_pdf_with_text_layer() {
        let dir = std::env::temp_dir().join(format!(
            "sepiola-reader-pdf-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("book.pdf");
        std::fs::write(&path, crate::book::build_test_pdf(&["Hello book"])).expect("write");
        let book = parse(&path).expect("pdf");
        assert!(book.is_pdf);
        assert!(book
            .chapters
            .iter()
            .any(|chapter| chapter.text.contains("Hello book")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_stext_layout() {
        let xml = r#"<page id="page1" width="612" height="792">
<line bbox="56 62 120 74">
<font size="12"><char quad="56.8 62.486 70.8 62.486 56.8 73.378 70.8 73.378" x="56.8" y="62.486" c="&#x4e09;"/>
<char quad="70.8 62.486 84.8 62.486 70.8 73.378 84.8 73.378" x="70.8" y="62.486" c="&#x56fd;"/>
<char quad="84.8 62.486 88.8 62.486 84.8 73.378 88.8 73.378" x="84.8" y="62.486" c="&quot;"/></font>
</line>
<line bbox="56 80 120 92">
<font size="12"><char quad="56 80 60 80 56 91 60 91" x="56" y="80" c="A"/></font>
</line>
</page>"#;
        let page = parse_stext(xml).expect("parse");
        assert_eq!(page.width, 612.0);
        assert_eq!(page.height, 792.0);
        assert_eq!(page.lines.len(), 2);
        assert_eq!(page.lines[0].chars.len(), 3);
        assert_eq!(page.lines[0].chars[0].c, '三');
        assert_eq!(page.lines[0].chars[2].c, '"');
        let rect = page.lines[0].chars[0].rect;
        assert!((rect.0 - 56.8).abs() < 0.01 && (rect.3 - 73.378).abs() < 0.01);
        assert_eq!(page.lines[1].chars[0].c, 'A');
    }

    #[test]
    fn reads_first_page_size() {
        let dir = std::env::temp_dir().join(format!(
            "sepiola-pdf-size-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("book.pdf");
        std::fs::write(&path, crate::book::build_test_pdf(&["Size check"])).expect("write");
        // 没有 mutool 的环境跳过。
        if page_count(&path).is_err() {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let (width, height) = page_size(&path).expect("page size");
        assert!((width - 612.0).abs() < 1.0);
        assert!((height - 792.0).abs() < 1.0);
        let sizes = page_sizes(&path).expect("page sizes");
        assert_eq!(sizes.len(), 1);
        assert!((sizes[0].0 - 612.0).abs() < 1.0);
        assert!((sizes[0].1 - 792.0).abs() < 1.0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn common_page_size_follows_the_majority_of_pages() {
        // 封面常与正文尺寸不同；渲染分辨率要按占多数的正文页算。
        let sizes = [
            (965.0, 726.0),
            (612.0, 792.0),
            (612.0, 792.0),
            (612.0, 792.0),
        ];

        assert_eq!(common_page_size(&sizes), Some((612.0, 792.0)));
        assert_eq!(common_page_size(&[]), None);
    }

    #[test]
    fn extracts_page_text_layout_from_real_pdf() {
        let dir = std::env::temp_dir().join(format!(
            "sepiola-pdf-stext-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("book.pdf");
        std::fs::write(&path, crate::book::build_test_pdf(&["Layout check"])).expect("write");
        // 没有 mutool 的环境跳过。
        if page_count(&path).is_err() {
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let layout = page_text_layout(&path, 1).expect("stext");
        assert!(layout.width > 0.0 && layout.height > 0.0);
        let text: String = layout
            .lines
            .iter()
            .flat_map(|line| line.chars.iter().map(|character| character.c))
            .collect();
        assert!(text.contains("Layout"), "text: {text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn renders_page_to_png_with_disk_cache() {
        let dir = std::env::temp_dir().join(format!(
            "sepiola-pdf-render-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("book.pdf");
        std::fs::write(&path, crate::book::build_test_pdf(&["Render me"])).expect("write");
        // 页数读取失败说明环境里没有 mutool，渲染测试无从谈起。
        let Ok(pages) = page_count(&path) else {
            std::fs::remove_dir_all(&dir).ok();
            return;
        };
        assert!(pages >= 1);
        let cache = dir.join("cache");
        let bytes = render_page_png(&path, 1, 96, &cache).expect("render");
        assert_eq!(&bytes[..4], &[0x89, b'P', b'N', b'G']);
        // 第二次直接命中缓存，内容一致。
        let again = render_page_png(&path, 1, 96, &cache).expect("cached");
        assert_eq!(bytes, again);
        std::fs::remove_dir_all(&dir).ok();
    }
}
