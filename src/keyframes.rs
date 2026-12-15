use crate::model::*;
use crate::sketch::{describe_event, describe_mark, settled_events};

const THUMB_WIDTH: usize = 64;
const THUMB_HEIGHT: usize = 36;
const THUMB_PIXELS: usize = THUMB_WIDTH * THUMB_HEIGHT;
const FRAME_GAP_MS: u64 = 750;

/// Sample the centers of a fixed grid; cost is independent of capture resolution.
fn luma_thumbnail(frame: &RgbaFrame) -> [f32; THUMB_PIXELS] {
    let mut thumbnail = [0.0; THUMB_PIXELS];
    if frame.width == 0 || frame.height == 0 {
        return thumbnail;
    }
    let width = frame.width as usize;
    let height = frame.height as usize;
    for y in 0..THUMB_HEIGHT {
        let sy = ((2 * y + 1) * height / (2 * THUMB_HEIGHT)).min(height - 1);
        for x in 0..THUMB_WIDTH {
            let sx = ((2 * x + 1) * width / (2 * THUMB_WIDTH)).min(width - 1);
            let offset = (sy * width + sx) * 4;
            if let Some(pixel) = frame.rgba.get(offset..offset + 3) {
                thumbnail[y * THUMB_WIDTH + x] = (0.2126 * pixel[0] as f32
                    + 0.7152 * pixel[1] as f32
                    + 0.0722 * pixel[2] as f32)
                    / 255.0;
            }
        }
    }
    thumbnail
}

fn thumbnail_diff(a: &[f32; THUMB_PIXELS], b: &[f32; THUMB_PIXELS]) -> f32 {
    (a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum::<f32>() / THUMB_PIXELS as f32).clamp(0.0, 1.0)
}

/// Combines global luma diff with localized `8×6`-block diff (using the 4th-highest block
/// so a moving cursor straddling up to a 2×2 block corner in a small region capture never
/// false-triggers, while real UI transitions across ≥4 blocks register cleanly).
fn scene_transition_diff(a: &[f32; THUMB_PIXELS], b: &[f32; THUMB_PIXELS]) -> f32 {
    let global = thumbnail_diff(a, b);
    const COLS: usize = 8;
    const ROWS: usize = 6;
    const BW: usize = THUMB_WIDTH / COLS;
    const BH: usize = THUMB_HEIGHT / ROWS;
    let mut top = [0.0_f32; 4];
    for by in 0..ROWS {
        for bx in 0..COLS {
            let mut sum = 0.0_f32;
            for y in (by * BH)..((by + 1) * BH) {
                let row = y * THUMB_WIDTH;
                for x in (bx * BW)..((bx + 1) * BW) {
                    let idx = row + x;
                    sum += (a[idx] - b[idx]).abs();
                }
            }
            let block_diff = sum / (BW * BH) as f32;
            if block_diff > top[3] {
                top[3] = block_diff;
                top.sort_by(|x, y| y.total_cmp(x));
            }
        }
    }
    global.max((top[3] * 1.4).clamp(0.0, 1.0))
}

const GRID: usize = 128;

/// Mean luma over a grid of up to `GRID`×`GRID` cells, so a thin line that appears changes its
/// cell.
struct LumaGrid {
    columns: usize,
    rows: usize,
    cells: Vec<f32>,
}

fn luma_grid(frame: &RgbaFrame) -> LumaGrid {
    let (width, height) = (frame.width as usize, frame.height as usize);
    let (columns, rows) = (width.min(GRID), height.min(GRID));
    // Large frames are sampled at up to four pixels per cell side.
    let step = (width.max(height) / (GRID * 4)).max(1);
    let cell_x: Vec<usize> = (0..width)
        .step_by(step)
        .map(|x| x * columns / width)
        .collect();
    let mut sums = vec![0_u32; columns * rows];
    let mut counts = vec![0_u32; columns * rows];
    let lines = frame.rgba.chunks_exact(width.max(1) * 4).take(height);
    for (y, line) in lines.enumerate().step_by(step) {
        let row = y * rows / height * columns;
        for (p, &x) in line.chunks_exact(4).step_by(step).zip(&cell_x) {
            // Rec. 709 luma in 1/256ths.
            sums[row + x] += (54 * p[0] as u32 + 183 * p[1] as u32 + 19 * p[2] as u32) >> 8;
            counts[row + x] += 1;
        }
    }
    let cells = sums
        .iter()
        .zip(&counts)
        .map(|(&sum, &n)| sum as f32 / 255.0 / n.max(1) as f32)
        .collect();
    LumaGrid {
        columns,
        rows,
        cells,
    }
}

/// The share of cells inside `rect` (normalized `[x0, y0, x1, y1]`) whose luma changed.
fn region_diff(a: &LumaGrid, b: &LumaGrid, rect: [f32; 4]) -> f32 {
    if (a.columns, a.rows) != (b.columns, b.rows) || a.cells.is_empty() {
        return 1.0;
    }
    let span = |lo: f32, hi: f32, n: usize| {
        let lo = ((lo * n as f32) as usize).min(n - 1);
        lo..((hi * n as f32).ceil() as usize).clamp(lo + 1, n)
    };
    let rows = span(rect[1], rect[3], a.rows);
    let columns = span(rect[0], rect[2], a.columns);
    let total = rows.len() * columns.len();
    let changed = rows
        .flat_map(|y| columns.clone().map(move |x| y * a.columns + x))
        .filter(|&i| (a.cells[i] - b.cells[i]).abs() > CELL_CHANGE)
        .count();
    changed as f32 / total as f32
}

#[cfg(test)]
pub fn luma_diff(a: &RgbaFrame, b: &RgbaFrame) -> f32 {
    thumbnail_diff(&luma_thumbnail(a), &luma_thumbnail(b))
}

struct Candidate {
    frame: usize,
    span: (u64, u64),
    score: f32,
    reason: KeyframeReason,
    marks: Vec<usize>,
    event: String,
    cursor: Option<[f32; 2]>,
}

fn nearest_frame(frames: &[&RgbaFrame], t: u64) -> usize {
    let after = frames.partition_point(|frame| frame.t_ms < t);
    if after == 0 {
        return 0;
    }
    if after == frames.len() {
        return after - 1;
    }
    if frames[after].t_ms.abs_diff(t) < frames[after - 1].t_ms.abs_diff(t) {
        after
    } else {
        after - 1
    }
}

/// Speech that starts a new thought: after clause punctuation, a pause, or a recognizer segment.
const CLAUSE_GAP_MS: u64 = 1_500;
/// A spoken cue only cuts a keyframe if its image differs from every keyframe already chosen.
const CUE_NOVELTY: f32 = 0.03;
/// Check the screen around the ink when compacting repeated taps or a full sheet.
const SAME_SCREEN: f32 = 0.05;
const INK_CONTEXT: f32 = 0.08;
const CELL_CHANGE: f32 = 0.04;
/// Limits for repeated silent taps on the same target.
const GROUP_MS: u64 = 20_000;
const GROUP_STROKES: usize = 12;
/// A keyframe owns too much when its stretch holds more words or time than this; a frame from
/// inside the stretch is added if the screen changed there.
const COVERAGE_WORDS: f32 = 100.0;
const COVERAGE_MS: f32 = 35_000.0;

/// A drawing is already a group of related strokes. Give it a separate image
/// even if the pixels underneath it never change. Only repeated silent taps
/// or an overflowing sheet need a screen comparison.
fn group_marks(
    frames: &[&RgbaFrame],
    marks: &[Mark],
    actions: &[u64],
    timed: bool,
    budget: usize,
) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..marks.len()).collect();
    order.sort_by_key(|&i| marks[i].t1);
    let compact_taps = !timed && marks.iter().any(|m| m.shape == Shape::Tap);
    if !compact_taps && order.len() <= budget {
        return order.into_iter().map(|i| vec![i]).collect();
    }
    let at: Vec<usize> = marks.iter().map(|m| nearest_frame(frames, m.t1)).collect();
    let mut drawn: Vec<usize> = (0..marks.len())
        .filter(|&i| marks[i].shape != Shape::Flag)
        .map(|i| at[i])
        .collect();
    drawn.sort_unstable();
    drawn.dedup();
    let grids: Vec<(usize, LumaGrid)> = std::thread::scope(|scope| {
        let workers: Vec<_> = drawn
            .chunks(drawn.len().div_ceil(6).max(1))
            .map(|chunk| {
                scope.spawn(move || -> Vec<_> {
                    chunk.iter().map(|&f| (f, luma_grid(frames[f]))).collect()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect()
    });
    let grid = |i: usize| {
        grids
            .iter()
            .find(|(f, _)| *f == at[i])
            .map(|(_, grid)| grid)
    };
    let drawn = |group: &[usize]| marks[group[0]].shape != Shape::Flag;
    let ink = |group: &[usize]| group.iter().map(|&i| marks[i].strokes.len()).sum::<usize>();
    // How far the screen around the marks' ink was, as each was drawn, from the screen at
    // `last`, where the keyframe will be.
    let spread = |group: &[usize], last: usize| {
        let [x0, y0, x1, y1] =
            group
                .iter()
                .chain([&last])
                .fold([1.0_f32, 1.0, 0.0, 0.0], |r, &j| {
                    let b = marks[j].box_norm;
                    [
                        r[0].min(b[0]),
                        r[1].min(b[1]),
                        r[2].max(b[2]),
                        r[3].max(b[3]),
                    ]
                });
        let around = [
            (x0 - INK_CONTEXT).max(0.0),
            (y0 - INK_CONTEXT).max(0.0),
            (x1 + INK_CONTEXT).min(1.0),
            (y1 + INK_CONTEXT).min(1.0),
        ];
        group
            .iter()
            .map(|&j| match (grid(j), grid(last)) {
                (Some(a), Some(b)) => region_diff(a, b, around),
                _ => 1.0,
            })
            .fold(0.0, f32::max)
    };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for i in order {
        let acted = |j: usize| {
            actions.partition_point(|&t| t <= marks[j].t1)
                < actions.partition_point(|&t| t < marks[i].t0)
        };
        match groups.last_mut() {
            Some(group)
                if compact_taps
                    && marks[i].shape == Shape::Tap
                    && marks[group[0]].shape == Shape::Tap
                    && marks[i]
                        .box_norm
                        .iter()
                        .zip(marks[group[0]].box_norm)
                        .all(|(a, b)| (a - b).abs() < 0.03)
                    && marks[i].t1.saturating_sub(marks[group[0]].t0) <= GROUP_MS
                    && ink(group) + marks[i].strokes.len() <= GROUP_STROKES
                    && !acted(*group.last().unwrap())
                    && spread(group, i) < SAME_SCREEN =>
            {
                group.push(i);
            }
            _ => groups.push(vec![i]),
        }
    }
    // `costs[k]` ranks merging group `k` into `k - 1`: on one screen by the ink they'd carry
    // together, so same-screen merges stay balanced, else by how far the screens differ. Flags
    // never merge.
    let cost = |groups: &[Vec<usize>], k: usize| {
        if k == 0 || !drawn(&groups[k - 1]) || !drawn(&groups[k]) {
            return None;
        }
        let merged = [&groups[k - 1][..], &groups[k]].concat();
        let spread = spread(&merged, *groups[k].last().unwrap());
        Some(if spread < SAME_SCREEN {
            (false, ink(&merged) as f32)
        } else {
            (true, spread)
        })
    };
    let mut costs: Vec<Option<(bool, f32)>> = (0..groups.len()).map(|k| cost(&groups, k)).collect();
    while groups.len() > budget {
        let Some(k) = (1..groups.len())
            .filter_map(|k| costs[k].map(|cost| (k, cost)))
            .min_by(|&(i, a), &(j, b)| {
                // For equal amounts of ink prefer neighbours close in time.
                let gap = |k: usize| {
                    let before = *groups[k - 1].last().unwrap();
                    marks[groups[k][0]].t0.saturating_sub(marks[before].t1)
                };
                a.0.cmp(&b.0)
                    .then(a.1.total_cmp(&b.1))
                    .then_with(|| gap(i).cmp(&gap(j)))
            })
            .map(|(k, _)| k)
        else {
            break;
        };
        let later = groups.remove(k);
        groups[k - 1].extend(later);
        costs.remove(k);
        costs[k - 1] = cost(&groups, k - 1);
        if k < groups.len() {
            costs[k] = cost(&groups, k);
        }
    }
    groups
}

/// Words that point at the screen. The strong ones are deliberate cues ("now", "look");
/// the rest are just as often filler ("I see why", "here and there", "that's weird"), so they
/// rank with ordinary scene changes and only break ties when they coincide with one.
fn spoken_cue(word: &str) -> Option<(&'static str, f32, bool)> {
    let word = word
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    [
        ("now", 58.0, true),
        ("here", 56.0, true),
        ("look", 58.0, true),
        ("watch", 58.0, true),
        ("see", 44.0, false),
        ("there", 44.0, false),
        ("this", 44.0, false),
        ("these", 44.0, false),
        ("that", 42.0, false),
        ("those", 42.0, false),
    ]
    .into_iter()
    .find(|(cue, _, _)| *cue == word)
}

fn ends_clause(text: &str, clause_words: usize) -> bool {
    let trimmed = text.trim_end_matches(['"', '\'', '”', '’', ')', ']']);
    trimmed.ends_with(['.', '!', '?', ';', ':']) || (clause_words >= 3 && trimmed.ends_with(','))
}

fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .count()
        .max(1)
}

#[derive(Clone, Copy)]
struct Anchor {
    start: u64,
    ink_end: Option<u64>,
}

impl Anchor {
    fn at(start: u64) -> Self {
        Self {
            start,
            ink_end: None,
        }
    }
}

/// The video sample can lag behind a long stroke or be identical for two marks.
/// Use the actual pen times, including when a missing transcript arrives later.
pub fn align_transcript<'a>(
    frames: impl Iterator<Item = &'a mut Keyframe>,
    marks: &[Mark],
    anchors: &[u64],
    transcript: &TranscriptData,
) {
    let frames: Vec<_> = frames.collect();
    let spans: Vec<_> = frames
        .iter()
        .enumerate()
        .map(|(i, frame)| {
            let shown = crate::sketch::marks_on(frame, marks);
            if let Some(first) = shown.first() {
                Anchor {
                    start: first.t0,
                    ink_end: shown.iter().map(|m| m.t1).max(),
                }
            } else {
                Anchor::at(anchors.get(i).copied().unwrap_or(frame.t))
            }
        })
        .collect();
    for (frame, said) in frames
        .into_iter()
        .zip(said_per_keyframe(&spans, transcript))
    {
        frame.said = said;
    }
}

/// Pick a word boundary in the gap between drawings. A phrase may start a
/// fraction before the pen lifts or after it lands. Never snap back through
/// the middle of a drawing. Without a break, use the nearer drawing.
fn drawing_cut(
    prev: Anchor,
    next: Anchor,
    units: &[(u64, u64, &str)],
    clauses: &[(u64, u64)],
) -> usize {
    const SLACK_MS: u64 = 300;
    let end = prev.ink_end.unwrap_or(prev.start);
    let middle = end.midpoint(next.start);
    let lo = end.saturating_sub(SLACK_MS).max(prev.start.midpoint(end));
    let hi = next
        .start
        .saturating_add(SLACK_MS)
        .min(next.start.midpoint(next.ink_end.unwrap_or(next.start)));
    let first = units.partition_point(|u| u.0 < lo);
    let cut = units
        .iter()
        .enumerate()
        .skip(first.max(1))
        .take_while(|(_, u)| u.0 <= hi)
        .filter_map(|(i, &(t, _, word))| {
            let clause = clauses.binary_search_by_key(&t, |c| c.0).is_ok();
            let join = matches!(
                word.trim().to_ascii_lowercase().as_str(),
                "and" | "but" | "then" | "now" | "also" | "next"
            );
            (clause || join).then_some((!clause, t.abs_diff(middle), i))
        })
        .min();
    cut.map_or_else(
        || {
            units
                .iter()
                .position(|&(t0, t1, _)| t0.midpoint(t1) >= middle)
                .unwrap_or(units.len())
        },
        |(_, _, i)| i,
    )
}

/// Partition in word order so that even identical words are assigned exactly once.
fn said_per_keyframe(anchors: &[Anchor], transcript: &TranscriptData) -> Vec<Option<String>> {
    if anchors.is_empty() {
        return Vec::new();
    }
    let mut units: Vec<(u64, u64, &str)> = if transcript.words.is_empty() {
        transcript
            .segments
            .iter()
            .map(|s| (s.t0, s.t1, s.text.as_str()))
            .collect()
    } else {
        transcript
            .words
            .iter()
            .map(|w| (w.t0, w.t1, w.text.as_str()))
            .collect()
    };
    units.retain(|unit| !unit.2.trim().is_empty());
    units.sort_by_key(|unit| unit.0);

    let mut clauses: Vec<(u64, u64)> = Vec::new();
    let mut previous: Option<(u64, &str)> = None;
    let mut clause_words = 0_usize;
    for &(t0, t1, text) in &units {
        let segment_start = transcript.segments.iter().any(|s| s.t0.abs_diff(t0) <= 20);
        let new_clause = previous.is_none_or(|(end, prev)| {
            ends_clause(prev, clause_words)
                || t0.saturating_sub(end) >= CLAUSE_GAP_MS
                || segment_start
        });
        match clauses.last_mut() {
            Some(clause) if !new_clause => {
                clause.1 = clause.1.max(t1);
                clause_words += word_count(text);
            }
            _ => {
                clauses.push((t0, t1));
                clause_words = word_count(text);
            }
        }
        previous = Some((t1, text));
    }
    let clause_start = |anchor: u64| {
        clauses
            .iter()
            .find(|(t0, t1)| *t0 <= anchor && anchor <= *t1)
            .map_or(anchor, |clause| clause.0)
    };
    let mut cuts = Vec::with_capacity(anchors.len() - 1);
    let mut last_start = clause_start(anchors[0].start);
    for pair in anchors.windows(2) {
        let (prev, next) = (pair[0], pair[1]);
        let mut start = clause_start(next.start);
        if start <= last_start {
            start = next.start.max(last_start.saturating_add(1));
        }
        last_start = start;
        let cut = if prev.ink_end.is_some() || next.ink_end.is_some() {
            drawing_cut(prev, next, &units, &clauses)
        } else {
            units.partition_point(|u| u.0.saturating_add(50) < start)
        };
        cuts.push(cut.max(cuts.last().copied().unwrap_or(0)));
    }

    let mut text = vec![String::new(); anchors.len()];
    for (i, (_, _, unit)) in units.into_iter().enumerate() {
        let unit = unit.trim();
        let mut index = cuts.partition_point(|&cut| cut <= i);
        // ASR words normally include their punctuation; separate punctuation tokens
        // and contractions should still produce natural text.
        let attached = unit.starts_with([',', '.', '!', '?', ';', ':', '’', '\'', ')', ']', '”']);
        // A separate punctuation token at a keyframe's start ends the one before.
        if attached && text[index].is_empty() && index > 0 {
            index -= 1;
        }
        let open = text[index].ends_with(['(', '[', '“']);
        if !text[index].is_empty() && !attached && !open {
            text[index].push(' ');
        }
        text[index].push_str(unit);
    }
    // Some transcribers supply full text without timings.
    if text.iter().all(String::is_empty) && !transcript.text.trim().is_empty() {
        text[0] = transcript.text.trim().to_owned();
    }
    text.into_iter()
        .map(|text| if text.is_empty() { None } else { Some(text) })
        .collect()
}

/// A sheet can run out of slots. Subdivide only this frame's words, so a
/// shared picture still has one quote per drawing in the pasted summary.
pub(crate) fn mark_quotes(marks: &[&Mark], words: &[&WordTiming]) -> Vec<Option<String>> {
    let anchors: Vec<_> = marks
        .iter()
        .map(|m| Anchor {
            start: m.t0,
            ink_end: Some(m.t1),
        })
        .collect();
    let transcript = TranscriptData {
        words: words.iter().copied().cloned().collect(),
        ..Default::default()
    };
    said_per_keyframe(&anchors, &transcript)
}

/// Select representative captured frames. Callers use `keyframe_budget` for the
/// default limit; an explicit zero requests no keyframes.
pub fn select_keyframes(
    frames: &[RgbaFrame],
    strokes: &[Stroke],
    marks: &mut [Mark],
    events: &[InteractionEvent],
    transcript: &TranscriptData,
    max_keyframes: usize,
) -> Vec<(Keyframe, RgbaFrame)> {
    for mark in marks.iter_mut() {
        mark.frame = None;
    }
    if frames.is_empty() || max_keyframes == 0 {
        return Vec::new();
    }
    let mut frames: Vec<_> = frames.iter().collect();
    frames.sort_by_key(|frame| frame.t_ms);
    let thumbnails: Vec<_> = if frames.len() >= 128 {
        let chunk_size = frames.len().div_ceil(6).max(1);
        std::thread::scope(|scope| {
            let workers: Vec<_> = frames
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> Vec<[f32; THUMB_PIXELS]> {
                        chunk.iter().map(|frame| luma_thumbnail(frame)).collect()
                    })
                })
                .collect();
            let mut out = Vec::with_capacity(frames.len());
            for worker in workers {
                out.extend(worker.join().unwrap());
            }
            out
        })
    } else {
        frames.iter().map(|frame| luma_thumbnail(frame)).collect()
    };
    let settled = settled_events(events);
    let actions: Vec<u64> = settled
        .iter()
        .filter_map(|event| match event {
            InteractionEvent::Click { t, .. } | InteractionEvent::Drag { t, .. } => Some(*t),
            _ => None,
        })
        .collect();
    let timed = !transcript.words.is_empty()
        || !transcript.segments.is_empty()
        || transcript.missing.as_ref().is_some_and(|m| m.retry);
    let mut candidates: Vec<Candidate> =
        group_marks(&frames, marks, &actions, timed, max_keyframes)
            .into_iter()
            .map(|group| {
                let (first, last) = (&marks[group[0]], &marks[*group.last().unwrap()]);
                Candidate {
                    frame: nearest_frame(&frames, last.t1),
                    span: (first.t0, last.t1),
                    score: 100.0,
                    reason: KeyframeReason::Mark,
                    event: group
                        .iter()
                        .map(|&i| describe_mark(&marks[i]))
                        .collect::<Vec<_>>()
                        .join("; "),
                    marks: group,
                    cursor: None,
                }
            })
            .collect();
    let deltas: Vec<_> = thumbnails
        .windows(2)
        .map(|pair| scene_transition_diff(&pair[0], &pair[1]))
        .collect();
    for event in settled {
        match &event {
            InteractionEvent::Click { t, x, y, .. }
            | InteractionEvent::Drag {
                t, x1: x, y1: y, ..
            } => {
                let end = match &event {
                    InteractionEvent::Drag { t1, .. } => *t1,
                    _ => *t,
                };
                let before = frames
                    .partition_point(|frame| frame.t_ms < *t)
                    .saturating_sub(1);
                // A short delay captures the result of the action rather than the
                // mouse-down state. Prefer an actual post-action frame when present.
                let first_after = frames.partition_point(|frame| frame.t_ms < end);
                let after = nearest_frame(&frames, end.saturating_add(250))
                    .max(first_after.min(frames.len() - 1));
                let delta = thumbnail_diff(&thumbnails[before], &thumbnails[after]);
                candidates.push(Candidate {
                    frame: after,
                    span: (*t, end),
                    score: 60.0 + 30.0 * delta,
                    reason: KeyframeReason::Click,
                    marks: Vec::new(),
                    event: describe_event(&event),
                    cursor: Some([*x, *y]),
                });
            }
            InteractionEvent::Point { t, x, y, .. } => candidates.push(Candidate {
                frame: nearest_frame(&frames, *t),
                span: (*t, *t),
                score: 55.0,
                reason: KeyframeReason::Laser,
                marks: Vec::new(),
                event: describe_event(&event),
                cursor: Some([*x, *y]),
            }),
            _ => {}
        }
    }
    for stroke in strokes.iter().filter(|s| s.laser) {
        let cursor = stroke.normalized_points().last().copied();
        let label = stroke
            .on
            .as_ref()
            .map(|on| format!(" “{on}”"))
            .unwrap_or_default();
        let position = cursor
            .map(|[x, y]| format!(" (x {x:.2}, y {y:.2})"))
            .unwrap_or_default();
        candidates.push(Candidate {
            frame: nearest_frame(&frames, stroke.t1),
            span: (stroke.t0, stroke.t1),
            score: 55.0,
            reason: KeyframeReason::Laser,
            marks: Vec::new(),
            event: format!("pointed at{label}{position}"),
            cursor,
        });
    }
    // A run of changing frames is one transition. Its last changed frame is
    // the settled view, avoiding several near-identical animation keyframes.
    let mut transitions: Vec<(usize, (u64, u64), f32)> = Vec::new();
    let mut transition: Option<(usize, u64, f32)> = None;
    for (i, &delta) in deltas.iter().enumerate() {
        if delta > 0.08 {
            let start_t = transition.map_or(frames[i].t_ms, |(_, t0, _)| t0);
            transition = Some((
                i + 1,
                start_t,
                transition.map_or(delta, |(_, _, max)| max.max(delta)),
            ));
        } else if let Some((frame, start_t, diff)) = transition.take() {
            transitions.push((frame, (start_t, frames[frame].t_ms), diff));
        }
    }
    if let Some((frame, start_t, diff)) = transition {
        transitions.push((frame, (start_t, frames[frame].t_ms), diff));
    }
    // A mark group's keyframe already shows the screen its marks were drawn on.
    let drawing: Vec<(u64, u64)> = candidates
        .iter()
        .filter(|c| !c.marks.is_empty())
        .map(|c| c.span)
        .collect();
    for &(frame, span, diff) in &transitions {
        let t = frames[frame].t_ms;
        if !drawing.iter().any(|&(t0, t1)| t0 <= t && t <= t1) {
            candidates.push(scene_candidate(frame, span, diff));
        }
    }
    // A pointing word is a deliberate cue ("if I say now, find the right image"). It looks for
    // a transition that starts around the word; otherwise it takes what was on screen as it
    // was said. Speech alone never cuts a keyframe over an unchanged screen: cues must show
    // something new (checked during selection), and pauses never cut at all.
    if !transcript.estimated {
        for word in &transcript.words {
            let Some((cue, score, strong)) = spoken_cue(&word.text) else {
                continue;
            };
            let snapped = transitions
                .iter()
                .filter(|(_, (start, _), _)| {
                    start.saturating_add(300) >= word.t0 && *start <= word.t0 + 1_200
                })
                .min_by_key(|(_, (start, _), _)| start.abs_diff(word.t0));
            let (frame, score, event) = match snapped {
                Some(&(frame, _, diff)) => (
                    frame,
                    score.max(40.0 + 40.0 * diff) + if strong { 6.0 } else { 1.0 },
                    format!("said “{cue}” as the screen changed"),
                ),
                None => (
                    nearest_frame(&frames, word.t0 + 150),
                    score,
                    format!("said “{cue}”"),
                ),
            };
            candidates.push(Candidate {
                frame,
                span: (word.t0, word.t0),
                score,
                reason: KeyframeReason::Speech,
                marks: Vec::new(),
                event,
                cursor: None,
            });
        }
    }
    if candidates.is_empty() {
        let mid = frames.len() / 2;
        let t = frames[mid].t_ms;
        candidates.push(Candidate {
            frame: mid,
            span: (t, t),
            score: 0.0,
            reason: KeyframeReason::Initial,
            marks: Vec::new(),
            event: "initial view".into(),
            cursor: None,
        });
    }
    candidates.sort_by(|a, b| {
        let a_unsnapped_speech =
            a.reason == KeyframeReason::Speech && !a.event.ends_with("as the screen changed");
        let b_unsnapped_speech =
            b.reason == KeyframeReason::Speech && !b.event.ends_with("as the screen changed");
        a.marks
            .is_empty()
            .cmp(&b.marks.is_empty())
            .then_with(|| a_unsnapped_speech.cmp(&b_unsnapped_speech))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| frames[a.frame].t_ms.cmp(&frames[b.frame].t_ms))
    });
    let admissible = |candidate: &Candidate, selected: &[Candidate]| {
        if !candidate.marks.is_empty() {
            return true;
        }
        // Too close to a chosen frame, or among the marks drawn into one, whose screen it repeats.
        let t = frames[candidate.frame].t_ms;
        if selected.iter().any(|other| {
            frames[other.frame].t_ms.abs_diff(t) < FRAME_GAP_MS
                || (!other.marks.is_empty() && other.span.0 <= t && t <= other.span.1)
        }) {
            return false;
        }
        !matches!(
            candidate.reason,
            KeyframeReason::Speech | KeyframeReason::SceneChange
        ) || selected.iter().all(|other| {
            scene_transition_diff(&thumbnails[other.frame], &thumbnails[candidate.frame])
                >= CUE_NOVELTY
        })
    };
    let mut pending: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
    let mut selected: Vec<Candidate> = Vec::new();
    for slot in pending.iter_mut() {
        if selected.len() == max_keyframes || slot.as_ref().is_none_or(|c| c.marks.is_empty()) {
            break;
        }
        selected.extend(slot.take());
    }
    cover_long_stretches(
        &mut selected,
        &mut pending,
        max_keyframes,
        &frames,
        transcript,
        &admissible,
    );
    // Past the base, keyframes are only for marks and coverage.
    for slot in pending.iter_mut() {
        if selected.len() >= max_keyframes.min(BASE_KEYFRAMES) {
            break;
        }
        if let Some(candidate) = slot.take_if(|c| admissible(c, &selected)) {
            selected.push(candidate);
        }
    }
    // Order-independent novelty pass: if a speech cue duplicates the screen of any visual/input
    // keyframe selected after it, drop the redundant speech cue (keeping at least one frame).
    if selected.len() > 1 {
        let non_speech_frames: Vec<usize> = selected
            .iter()
            .filter(|c| c.reason != KeyframeReason::Speech)
            .map(|c| c.frame)
            .collect();
        if !non_speech_frames.is_empty() {
            selected.retain(|c| {
                c.reason != KeyframeReason::Speech
                    || non_speech_frames.iter().all(|&other_frame| {
                        scene_transition_diff(&thumbnails[other_frame], &thumbnails[c.frame])
                            >= CUE_NOVELTY
                    })
            });
        }
    }
    selected.sort_by_key(|candidate| frames[candidate.frame].t_ms);
    let anchors: Vec<u64> = selected
        .iter()
        .map(|c| c.span.0.min(frames[c.frame].t_ms))
        .collect();
    let mut out: Vec<_> = selected
        .into_iter()
        .enumerate()
        .map(|(i, candidate)| {
            let index = i + 1;
            let file = format!("frames/frame-{index:02}.png");
            for &j in &candidate.marks {
                marks[j].frame = Some(file.clone());
            }
            let mark_id = candidate.marks.first().map(|&j| marks[j].id.clone());
            let frame = frames[candidate.frame];
            (
                Keyframe {
                    index,
                    t: frame.t_ms,
                    reason: candidate.reason,
                    file,
                    event: candidate.event,
                    said: None,
                    mark_id,
                    cursor: candidate.cursor,
                },
                frame.clone(),
            )
        })
        .collect();
    align_transcript(out.iter_mut().map(|(k, _)| k), marks, &anchors, transcript);
    out
}

/// Splits stretches a keyframe owns that hold more than `COVERAGE_WORDS` or `COVERAGE_MS`, with a
/// frame from inside them when the screen changed there: the best-ranked candidate that leaves no
/// part above three quarters of the stretch, else the most even split. Like the transcript, the
/// first keyframe's stretch starts at the beginning; but a frame added before it must also split
/// that lead-in evenly, so it lands mid-gap rather than beside the first keyframe.
fn cover_long_stretches(
    selected: &mut Vec<Candidate>,
    pending: &mut [Option<Candidate>],
    max_keyframes: usize,
    frames: &[&RgbaFrame],
    transcript: &TranscriptData,
    admissible: &dyn Fn(&Candidate, &[Candidate]) -> bool,
) {
    let mut words: Vec<(u64, usize)> = if transcript.words.is_empty() {
        transcript
            .segments
            .iter()
            .map(|s| (s.t0, word_count(&s.text)))
            .collect()
    } else {
        transcript
            .words
            .iter()
            .filter(|w| w.text.chars().any(char::is_alphanumeric))
            .map(|w| (w.t0, 1))
            .collect()
    };
    words.sort_unstable();
    let counted: Vec<usize> = std::iter::once(0)
        .chain(words.iter().scan(0, |sum, &(_, n)| {
            *sum += n;
            Some(*sum)
        }))
        .collect();
    let end = frames
        .last()
        .map_or(0, |f| f.t_ms)
        .max(words.last().map_or(0, |w| w.0))
        + 1;
    let size = |(a, b): (u64, u64)| {
        let said = counted[words.partition_point(|w| w.0 < b)]
            - counted[words.partition_point(|w| w.0 < a)];
        (said as f32 / COVERAGE_WORDS).max((b - a) as f32 / COVERAGE_MS)
    };
    // What each keyframe owns, or (`seen`) what each frame shows until the next, with the lead-in
    // apart.
    let stretches = |anchors: &[u64], seen: bool| -> Vec<(u64, u64)> {
        let bounds: Vec<u64> = std::iter::once(0)
            .chain(anchors.iter().skip(usize::from(!seen)).copied())
            .chain([end])
            .collect();
        bounds.windows(2).map(|pair| (pair[0], pair[1])).collect()
    };
    let worst_within = |pieces: Vec<(u64, u64)>, (a, b): (u64, u64)| {
        pieces
            .into_iter()
            .filter(|&(s, e)| s >= a && e <= b)
            .map(size)
            .fold(0.0, f32::max)
    };
    let anchor = |c: &Candidate| c.span.0.min(frames[c.frame].t_ms);
    // The best-ranked frame goes first, as it would without coverage.
    if selected.is_empty()
        && let Some(slot) = pending
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|c| admissible(c, selected)))
    {
        selected.extend(slot.take());
    }
    let mut rejected = vec![false; pending.len()];
    while selected.len() < max_keyframes {
        let mut anchors: Vec<u64> = selected.iter().map(anchor).collect();
        anchors.sort_unstable();
        let mut long: Vec<(f32, (u64, u64))> = stretches(&anchors, false)
            .into_iter()
            .map(|stretch| (size(stretch), stretch))
            .filter(|(size, _)| *size > 1.0)
            .collect();
        long.sort_by(|x, y| y.0.total_cmp(&x.0));
        let mut pick = None;
        'stretches: for (whole, (a, b)) in long {
            // (uneven, worst part, worst part of what was seen, rank)
            let mut options: Vec<(bool, f32, f32, usize)> = Vec::new();
            for (i, slot) in pending.iter().enumerate() {
                let Some(candidate) = slot.as_ref().filter(|_| !rejected[i]) else {
                    continue;
                };
                let x = anchor(candidate);
                let Err(at) = anchors.binary_search(&x) else {
                    continue;
                };
                if x < a || x >= b {
                    continue;
                }
                let mut with = anchors.clone();
                with.insert(at, x);
                let worst = worst_within(stretches(&with, false), (a, b));
                let gap = stretches(&anchors, true)
                    .into_iter()
                    .find(|&(s, e)| s <= x && x < e)
                    .unwrap_or((a, b));
                let seen = worst_within(stretches(&with, true), gap);
                if worst < whole {
                    let uneven = worst > 0.75 * whole || seen > 0.75 * size(gap);
                    options.push((uneven, worst, seen, i));
                }
            }
            options.sort_by(|p, q| {
                p.0.cmp(&q.0).then_with(|| {
                    if p.0 {
                        p.1.total_cmp(&q.1).then(p.2.total_cmp(&q.2))
                    } else {
                        p.3.cmp(&q.3)
                    }
                })
            });
            for (_, _, _, i) in options {
                if pending[i].as_ref().is_some_and(|c| admissible(c, selected)) {
                    pick = Some(i);
                    break 'stretches;
                }
                rejected[i] = true;
            }
        }
        let Some(i) = pick else { break };
        selected.extend(pending[i].take());
    }
}

fn scene_candidate(frame: usize, span: (u64, u64), diff: f32) -> Candidate {
    Candidate {
        frame,
        span,
        score: 40.0 + 40.0 * diff,
        reason: KeyframeReason::SceneChange,
        marks: Vec::new(),
        event: "scene changed".into(),
        cursor: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(t: u64, gray: u8) -> RgbaFrame {
        RgbaFrame::new(t, 2, 2, [gray, gray, gray, 255].repeat(4))
    }

    fn mark(id: &str, t: u64) -> Mark {
        Mark {
            id: id.into(),
            strokes: vec![0],
            t0: t.saturating_sub(100),
            t1: t,
            box_norm: [0.5; 4],
            shape: Shape::Tap,
            from: None,
            to: None,
            pin: None,
            on: None,
            description: "tapped x 0.50, y 0.50".into(),
            frame: None,
        }
    }

    fn click(t: u64) -> InteractionEvent {
        InteractionEvent::Click {
            t,
            x: 0.5,
            y: 0.5,
            label: None,
            role: None,
            button: None,
        }
    }

    #[test]
    fn luma_is_normalized_and_resolution_independent() {
        assert_eq!(luma_diff(&frame(0, 0), &frame(1, 0)), 0.0);
        assert!((luma_diff(&frame(0, 0), &frame(1, 255)) - 1.0).abs() < 0.001);
        assert!((luma_diff(&frame(0, 0), &frame(1, 128)) - 128.0 / 255.0).abs() < 0.001);
        let larger = RgbaFrame::new(0, 128, 72, [128, 128, 128, 255].repeat(128 * 72));
        assert_eq!(luma_diff(&frame(0, 128), &larger), 0.0);
    }

    #[test]
    fn repeated_silent_taps_on_one_target_can_share_a_keyframe() {
        let frames = vec![
            frame(0, 0),
            frame(1000, 255),
            frame(2000, 255),
            frame(2200, 255),
        ];
        let mut marks = vec![mark("m1", 2000), mark("m2", 2200), mark("m3", 2200)];
        let selected = select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[click(750)],
            &TranscriptData::default(),
            2,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].0.reason, KeyframeReason::Click);
        let grouped = &selected[1].0;
        assert_eq!(grouped.reason, KeyframeReason::Mark);
        assert_eq!((grouped.t, grouped.mark_id.as_deref()), (2200, Some("m1")));
        assert!(
            marks
                .iter()
                .all(|m| m.frame.as_deref() == Some("frames/frame-02.png"))
        );
    }

    #[test]
    fn every_mark_gets_a_keyframe_within_the_budget() {
        // Eight marks on eight different screens, two of them nearly alike.
        let grays = [0, 40, 80, 120, 160, 164, 210, 250];
        let frames: Vec<_> = grays
            .iter()
            .enumerate()
            .map(|(i, &g)| frame(i as u64 * 2_000 + 1_000, g))
            .collect();
        let mut marks: Vec<_> = (0..8)
            .map(|i| mark(&format!("m{}", i + 1), i * 2_000 + 1_000))
            .collect();
        let selected =
            select_keyframes(&frames, &[], &mut marks, &[], &TranscriptData::default(), 7);
        assert_eq!(selected.len(), 7);
        assert!(marks.iter().all(|m| m.frame.is_some()));
        // The two alike screens were merged, onto the later one.
        assert_eq!(marks[4].frame, marks[5].frame);
        assert_eq!(selected[4].0.t, 11_000);

        // On one unchanged screen, marks group until they span more than `GROUP_MS`.
        let frames: Vec<_> = (0..=50).map(|i| frame(i * 1_000, 128)).collect();
        let mut marks: Vec<_> = [2_000, 9_000, 20_000, 33_000, 40_000]
            .iter()
            .enumerate()
            .map(|(i, &t)| mark(&format!("m{}", i + 1), t))
            .collect();
        let selected = select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        let at: Vec<_> = selected.iter().map(|(k, _)| k.t).collect();
        assert_eq!(at, [20_000, 40_000]);
        assert!(marks.iter().all(|m| m.frame.is_some()));
    }

    #[test]
    fn scene_changes_select_the_settled_view() {
        let frames = vec![
            frame(0, 0),
            frame(1000, 80),
            frame(1250, 160),
            frame(1500, 255),
            frame(1750, 255),
        ];
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &[],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.reason, KeyframeReason::SceneChange);
        assert_eq!(selected[0].0.t, 1500);
        assert_eq!(selected[0].1.rgba, frames[3].rgba);
    }

    #[test]
    fn nearby_candidates_are_deduplicated_using_capture_times() {
        let frames: Vec<_> = (0..=12).map(|i| frame(i * 250, 128)).collect();
        let events = vec![click(1000), click(1100), click(2300)];
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &events,
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 2);
        assert!(selected[1].0.t - selected[0].0.t >= FRAME_GAP_MS);
        assert_eq!(selected[0].0.index, 1);
        assert_eq!(selected[1].0.file, "frames/frame-02.png");
    }

    #[test]
    fn transcript_words_partition_without_duplicates_or_gaps() {
        let frames = vec![frame(1000, 0), frame(4000, 255)];
        let mut marks = vec![mark("m1", 1000), mark("m2", 4000)];
        let transcript = TranscriptData {
            text: "Make this smaller, and move that.".into(),
            words: [
                (0, "Make"),
                (1000, "this"),
                (2000, "smaller"),
                (2100, ","),
                (3000, "and"),
                (4000, "move"),
                (7000, "that."),
            ]
            .into_iter()
            .map(|(t, text)| WordTiming {
                t0: t,
                t1: t + 100,
                text: text.into(),
            })
            .collect(),
            segments: vec![TranscriptSegment {
                t0: 0,
                t1: 7100,
                text: "Make this smaller, and move that.".into(),
            }],
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut marks, &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected[0].0.said.as_deref(), Some("Make this smaller,"));
        assert_eq!(selected[1].0.said.as_deref(), Some("and move that."));
    }

    #[test]
    fn segment_only_transcript_is_assigned_once() {
        let frames = vec![frame(1000, 0), frame(5000, 0)];
        let events = vec![click(1000), click(5000)];
        let transcript = TranscriptData {
            segments: vec![
                TranscriptSegment {
                    t0: 0,
                    t1: 2000,
                    text: "First thought.".into(),
                },
                TranscriptSegment {
                    t0: 4000,
                    t1: 6000,
                    text: "Second thought.".into(),
                },
            ],
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut [], &events, &transcript, MAX_KEYFRAMES);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].0.said.as_deref(), Some("First thought."));
        assert_eq!(selected[1].0.said.as_deref(), Some("Second thought."));

        // Speech alone over a static screen should not cut extra keyframes.
        let static_speech =
            select_keyframes(&frames, &[], &mut [], &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(static_speech.len(), 1);
        assert_eq!(static_speech[0].0.reason, KeyframeReason::Initial);
        // Words spoken during a long mark span stay attached to that mark even when
        // the post-mark keyframe timestamp is near the end of the stroke.
        let mut long_marks = vec![
            Mark {
                t0: 500,
                t1: 600,
                ..mark("m1", 600)
            },
            Mark {
                t0: 1800,
                t1: 5000,
                ..mark("m2", 5000)
            },
        ];
        let span_frames = vec![frame(600, 0), frame(5000, 255)];
        let span_transcript = TranscriptData {
            words: [
                (400, "First."),
                (2000, "Started"),
                (2600, "drawing"),
                (4800, "this."),
            ]
            .into_iter()
            .map(|(t, text)| WordTiming {
                t0: t,
                t1: t + 100,
                text: text.into(),
            })
            .collect(),
            ..Default::default()
        };
        let span_selected = select_keyframes(
            &span_frames,
            &[],
            &mut long_marks,
            &[],
            &span_transcript,
            MAX_KEYFRAMES,
        );
        assert_eq!(span_selected[0].0.said.as_deref(), Some("First."));
        assert_eq!(
            span_selected[1].0.said.as_deref(),
            Some("Started drawing this.")
        );
    }

    fn words(list: &[(u64, &str)]) -> Vec<WordTiming> {
        list.iter()
            .map(|&(t, text)| WordTiming {
                t0: t,
                t1: t + 200,
                text: text.into(),
            })
            .collect()
    }

    #[test]
    fn consecutive_drawings_keep_their_phrases_on_an_unchanged_screen() {
        let frames: Vec<_> = (0..=40).map(|i| frame(i * 250, 90)).collect();
        let mut marks: Vec<_> = [(500, 1_450), (2_850, 3_300), (4_400, 6_000), (7_300, 8_100)]
            .into_iter()
            .enumerate()
            .map(|(i, (t0, t1))| Mark {
                t0,
                shape: Shape::Circle,
                strokes: vec![i],
                ..mark(&format!("m{i}"), t1)
            })
            .collect();
        let transcript = TranscriptData {
            words: words(&[
                (0, "Keep"),
                (500, "this"),
                (900, "size,"),
                (1_300, "but"),
                (1_600, "give"),
                (1_900, "the"),
                (2_700, "label"),
                (3_200, "space"),
                (3_750, "and"),
                (4_200, "move"),
                (4_500, "this"),
                (5_300, "up"),
                (5_800, "here."),
                (6_700, "Leave"),
                (7_000, "that"),
                (8_000, "alone."),
            ]),
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut marks, &[], &transcript, 6);
        let expected = [
            Some("Keep this size,"),
            Some("but give the label space"),
            Some("and move this up here."),
            Some("Leave that alone."),
        ];
        assert_eq!(
            selected
                .iter()
                .map(|(k, _)| k.said.as_deref())
                .collect::<Vec<_>>(),
            expected
        );
        for ((k, _), m) in selected.iter().zip(&marks) {
            assert_eq!(crate::sketch::marks_on(k, &marks), [m]);
        }
        let mut again: Vec<_> = selected.into_iter().map(|(k, _)| k).collect();
        for k in &mut again {
            k.said = None;
        }
        align_transcript(again.iter_mut(), &marks, &[], &transcript);
        assert_eq!(
            again.iter().map(|k| k.said.as_deref()).collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn one_video_sample_does_not_collapse_two_spoken_targets() {
        let mut marks = [mark("m1", 600), mark("m2", 1_000)];
        let transcript = TranscriptData {
            words: words(&[(300, "move"), (550, "this"), (800, "keep"), (970, "this")]),
            ..Default::default()
        };
        let selected = select_keyframes(&[frame(750, 80)], &[], &mut marks, &[], &transcript, 6);
        assert_eq!(selected.len(), 2);
        assert_ne!(marks[0].frame, marks[1].frame);
        assert_eq!(selected[0].0.said.as_deref(), Some("move this"));
        assert_eq!(selected[1].0.said.as_deref(), Some("keep this"));
    }

    #[test]
    fn short_recordings_can_show_more_than_six_drawings() {
        let frames: Vec<_> = (1..=9).map(|i| frame(i * 1_000, 50)).collect();
        let mut marks: Vec<_> = frames
            .iter()
            .enumerate()
            .map(|(i, f)| Mark {
                shape: Shape::Underline,
                strokes: vec![i],
                ..mark(&format!("m{i}"), f.t_ms)
            })
            .collect();
        let budget = keyframe_budget(10_000, marks.len());
        let selected = select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[],
            &TranscriptData::default(),
            budget,
        );
        assert_eq!(selected.len(), marks.len());
        assert_eq!(keyframe_budget(10_000, 30), MAX_KEYFRAMES);
    }

    #[test]
    fn spoken_cues_never_duplicate_an_unchanged_screen() {
        let frames: Vec<_> = (0..=20).map(|i| frame(i * 250, 90)).collect();
        let transcript = TranscriptData {
            words: words(&[
                (500, "Look"),
                (700, "at"),
                (900, "this."),
                (3000, "Now"),
                (3200, "it's"),
                (3400, "stuck."),
            ]),
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut [], &[], &transcript, MAX_KEYFRAMES);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.reason, KeyframeReason::Speech);
        assert_eq!(
            selected[0].0.said.as_deref(),
            Some("Look at this. Now it's stuck.")
        );

        // Even when a scene change (score < 58) settles onto a screen and a strong unsnapped
        // cue ("Look", score 58) is spoken later over that same settled screen, cue novelty
        // must be enforced order-independently so the settled screen is not duplicated.
        let mut changing: Vec<_> = (0..=20).map(|i| frame(i * 250, 40)).collect();
        for f in changing.iter_mut().filter(|f| f.t_ms >= 1_000) {
            *f = frame(f.t_ms, 90);
        }
        let cue_after_change = TranscriptData {
            words: words(&[(3_500, "Look"), (3_700, "here.")]),
            ..Default::default()
        };
        let selected2 = select_keyframes(
            &changing,
            &[],
            &mut [],
            &[],
            &cue_after_change,
            MAX_KEYFRAMES,
        );
        assert_eq!(selected2.len(), 1);
        assert_eq!(selected2[0].0.reason, KeyframeReason::SceneChange);
    }

    #[test]
    fn short_comma_lead_in_stays_with_its_clause() {
        let frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 128)).collect();
        let transcript = TranscriptData {
            words: words(&[
                (200, "The"),
                (400, "message"),
                (600, "was"),
                (800, "received."),
                (2_000, "Um,"),
                (2_300, "Or"),
                (2_500, "it"),
                (2_700, "should"),
                (2_900, "appear."),
            ]),
            ..Default::default()
        };
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &[click(500), click(2_600)],
            &transcript,
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(
            selected[0].0.said.as_deref(),
            Some("The message was received.")
        );
        assert_eq!(
            selected[1].0.said.as_deref(),
            Some("Um, Or it should appear.")
        );
    }

    #[test]
    fn a_spoken_cue_finds_the_change_it_points_at() {
        // The screen changes 0.6 s after "now"; the cue picks the settled view, and its clause
        // starts that keyframe's text.
        let mut frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 40)).collect();
        for f in frames.iter_mut().filter(|f| f.t_ms >= 3_250) {
            *f = frame(f.t_ms, 220);
        }
        let transcript = TranscriptData {
            words: words(&[
                (200, "Here's"),
                (400, "the"),
                (600, "list."),
                (2_400, "Watch"),
                (2_600, "it"),
                (2_800, "now."),
            ]),
            ..Default::default()
        };
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &[click(500)],
            &transcript,
            MAX_KEYFRAMES,
        );
        assert_eq!(
            selected.len(),
            2,
            "{:?}",
            selected.iter().map(|k| &k.0).collect::<Vec<_>>()
        );
        assert_eq!(selected[1].0.t, 3_250);
        assert_eq!(selected[1].0.reason, KeyframeReason::Speech);
        assert_eq!(selected[0].0.said.as_deref(), Some("Here's the list."));
        assert_eq!(selected[1].0.said.as_deref(), Some("Watch it now."));
    }

    #[test]
    fn estimated_word_times_do_not_cut_keyframes() {
        let mut frames: Vec<_> = (0..=8).map(|i| frame(i * 250, 40)).collect();
        frames.push(frame(2_500, 220));
        let transcript = TranscriptData {
            words: words(&[(1_000, "now")]),
            estimated: true,
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut [], &[], &transcript, MAX_KEYFRAMES);
        assert!(
            selected
                .iter()
                .all(|k| k.0.reason != KeyframeReason::Speech)
        );
    }

    #[test]
    fn an_action_mid_sentence_takes_the_sentence_from_its_start() {
        let frames: Vec<_> = (0..=24).map(|i| frame(i * 250, 128)).collect();
        let transcript = TranscriptData {
            words: words(&[
                (100, "First"),
                (300, "the"),
                (500, "header."),
                (2_000, "When"),
                (2_200, "I"),
                (2_400, "tap"),
                (2_600, "it,"),
                (2_800, "nothing."),
            ]),
            ..Default::default()
        };
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &[click(400), click(2_450)],
            &transcript,
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].0.said.as_deref(), Some("First the header."));
        assert_eq!(
            selected[1].0.said.as_deref(),
            Some("When I tap it, nothing.")
        );
    }

    #[test]
    fn flags_are_priority_keyframes() {
        let frames: Vec<_> = (0..=8).map(|i| frame(i * 250, 128)).collect();
        let mut marks = vec![Mark {
            strokes: Vec::new(),
            t0: 1_500,
            shape: Shape::Flag,
            ..mark("f1", 1_500)
        }];
        let selected = select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[click(1_600)],
            &TranscriptData::default(),
            1,
        );
        assert_eq!(selected[0].0.mark_id.as_deref(), Some("f1"));
        assert_eq!(selected[0].0.t, 1_500);
    }

    #[test]
    fn long_talk_over_a_changing_screen_gets_more_than_one_frame() {
        // Two minutes of steady talk. Small changes at 0:30 and 1:00, then bigger ones at the end
        // that outrank them: ranked alone, the first keyframe would own a minute and a half.
        let gray = |t: u64| match t {
            ..30_000 => 20,
            ..60_000 => 50,
            ..90_000 => 80,
            ..100_000 => 180,
            ..110_000 => 250,
            ..115_000 => 140,
            _ => 220,
        };
        let frames: Vec<_> = (0..=240).map(|i| frame(i * 500, gray(i * 500))).collect();
        let talk: Vec<(u64, &str)> = (0..240).map(|i| (i * 500, "word")).collect();
        let transcript = TranscriptData {
            words: words(&talk),
            ..Default::default()
        };
        let selected = select_keyframes(&frames, &[], &mut [], &[], &transcript, 4);
        let at: Vec<_> = selected.iter().map(|(k, _)| k.t).collect();
        assert_eq!(at.len(), 4, "{at:?}");
        assert!(at[0] <= 30_000 && at[1] <= 60_000, "{at:?}");
        // The first keyframe owns the lead-in too: a minute here, not a minute and a half.
        let most = selected
            .iter()
            .map(|(k, _)| word_count(k.said.as_deref().unwrap_or("")))
            .max();
        assert!(most <= Some(120), "{most:?}");

        // The same talk over an unchanged screen stays one frame.
        let still: Vec<_> = (0..=240).map(|i| frame(i * 500, 90)).collect();
        assert_eq!(
            select_keyframes(&still, &[], &mut [], &[], &transcript, MAX_KEYFRAMES).len(),
            1
        );
    }

    #[test]
    fn a_long_lead_in_is_split_near_its_middle() {
        // One strong late change ranks first; of the small earlier ones, coverage takes the one
        // nearest the middle of the lead-in, not the one beside the late frame.
        let gray = |t: u64| match t {
            ..30_000 => 20,
            ..70_000 => 50,
            ..130_000 => 80,
            ..138_000 => 110,
            _ => 210,
        };
        let frames: Vec<_> = (0..=300).map(|i| frame(i * 500, gray(i * 500))).collect();
        let selected = select_keyframes(&frames, &[], &mut [], &[], &TranscriptData::default(), 2);
        let at: Vec<_> = selected.iter().map(|(k, _)| k.t).collect();
        assert_eq!(at, [70_000, 138_000]);
    }

    #[test]
    fn groups_close_at_a_click_or_too_much_ink() {
        let frames: Vec<_> = (0..=40).map(|i| frame(i * 250, 128)).collect();
        let mut marks = vec![mark("m1", 2_000), mark("m2", 4_000)];
        select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[click(3_000)],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_ne!(marks[0].frame, marks[1].frame);

        let heavy = |id: &str, t: u64| Mark {
            strokes: (0..5).collect(),
            ..mark(id, t)
        };
        let mut marks = vec![heavy("m1", 2_000), heavy("m2", 4_000), heavy("m3", 6_000)];
        select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_eq!(marks[0].frame, marks[1].frame);
        assert_ne!(marks[1].frame, marks[2].frame);
    }

    #[test]
    fn same_screen_merges_stay_balanced() {
        // Six marks on one screen, kept apart by clicks, merged to fit three slots.
        let frames: Vec<_> = (0..=60).map(|i| frame(i * 250, 128)).collect();
        let mut marks: Vec<_> = (0..6)
            .map(|i| mark(&format!("m{}", i + 1), 1_000 + i * 2_000))
            .collect();
        let clicks: Vec<_> = (0..5).map(|i| click(2_000 + i * 2_000)).collect();
        select_keyframes(
            &frames,
            &[],
            &mut marks,
            &clicks,
            &TranscriptData::default(),
            3,
        );
        let frames_of: Vec<_> = marks.iter().map(|m| m.frame.clone().unwrap()).collect();
        assert_eq!(frames_of[0], frames_of[1]);
        assert_eq!(frames_of[2], frames_of[3]);
        assert_eq!(frames_of[4], frames_of[5]);
        assert_ne!(frames_of[1], frames_of[2]);
        assert_ne!(frames_of[3], frames_of[4]);
    }

    #[test]
    fn nothing_cuts_into_a_drawing_session() {
        let frames: Vec<_> = (0..=40).map(|i| frame(i * 250, 128)).collect();
        let mut marks = vec![mark("m1", 2_000), mark("m2", 6_000)];
        let point = InteractionEvent::Point {
            t: 4_000,
            x: 0.5,
            y: 0.5,
            label: None,
        };
        let selected = select_keyframes(
            &frames,
            &[],
            &mut marks,
            &[point],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.reason, KeyframeReason::Mark);
    }

    #[test]
    fn the_budget_grows_with_duration() {
        let budget: Vec<_> = [8_000, 39_999, 40_000, 67_600, 140_000, 268_000]
            .map(|ms| keyframe_budget(ms, 0))
            .into();
        assert_eq!(budget, [6, 6, 7, 8, 12, 12]);
    }

    #[test]
    fn fallback_and_empty_inputs() {
        let frames = vec![frame(0, 0), frame(1000, 0), frame(2000, 0)];
        let selected = select_keyframes(
            &frames,
            &[],
            &mut [],
            &[],
            &TranscriptData::default(),
            MAX_KEYFRAMES,
        );
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0.reason, KeyframeReason::Initial);
        assert_eq!(selected[0].0.t, 1000);
        assert!(
            select_keyframes(&frames, &[], &mut [], &[], &TranscriptData::default(), 0).is_empty()
        );
        assert!(
            select_keyframes(
                &[],
                &[],
                &mut [],
                &[],
                &TranscriptData::default(),
                MAX_KEYFRAMES
            )
            .is_empty()
        );
    }

    #[test]
    fn a_punctuation_token_at_a_keyframes_start_ends_the_one_before() {
        let transcript = TranscriptData {
            words: [
                (0, "Lots"),
                (500, "of"),
                (900, "glitches"),
                (5_000, "."),
                (5_200, "Yeah"),
            ]
            .into_iter()
            .map(|(t, text)| WordTiming {
                t0: t,
                t1: t + 100,
                text: text.into(),
            })
            .collect(),
            ..Default::default()
        };
        assert_eq!(
            said_per_keyframe(&[Anchor::at(1_000), Anchor::at(5_000)], &transcript),
            [Some("Lots of glitches.".into()), Some("Yeah".into())]
        );
    }
}
