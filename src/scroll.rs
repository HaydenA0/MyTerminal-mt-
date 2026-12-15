//! Smooth scrolling: when a block of rows moves up or down between frames (nvim, tmux,
//! less, our own history), notice it and slide the rows into place over a few frames.
//! Programs only ever send the final screen, so the motion is worked out by comparing
//! each new screen with the previous one.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

type Cells = Vec<Option<vt100::Cell>>;

/// A block must be at least this many rows to count as scrolling (not just an edit).
const MIN_ROWS: usize = 3;

pub struct Animation {
    pub top: u16,    // first row of the region that scrolled
    pub bottom: u16, // last row (inclusive)
    lines: f32,      // how far (in rows) the content started from where it is now
    start: Instant,
    /// Rows that scrolled out of the region, so they can slide out instead of vanishing:
    /// (virtual row, which may be outside top..=bottom, and its cells)
    pub leaving: Vec<(i32, Cells)>,
}

#[derive(Default)]
pub struct SmoothScroll {
    /// How long the slide takes (seconds); 0 = no smooth scrolling
    pub duration: f32,
    prev_hashes: Vec<u64>,
    prev_cells: Cells,
    prev_size: (u16, u16),
    anim: Option<Animation>,
}

impl SmoothScroll {
    /// Feed every new screen (cells row by row).
    pub fn update(&mut self, cells: &[Option<vt100::Cell>], rows: u16, cols: u16) {
        // The grid changed size: a running slide is for rows that may not exist anymore,
        // and the new screen can't be compared with the old one
        if (rows, cols) != self.prev_size {
            self.anim = None;
        }
        let same_size = (rows, cols) == self.prev_size;
        self.prev_size = (rows, cols);
        let cols = cols as usize;
        let hashes: Vec<u64> = cells.chunks(cols).map(row_hash).collect();
        if self.duration > 0.0 && same_size && hashes != self.prev_hashes {
            if let Some((k, a, b)) = detect(&self.prev_hashes, &hashes) {
                self.start(k, a, b, rows, cols);
            }
        }
        self.prev_hashes = hashes;
        self.prev_cells = cells.to_vec();
    }

    /// The running animation and how far (in rows) to shift its region right now.
    pub fn current(&mut self) -> Option<(&Animation, f32)> {
        let t = self.anim.as_ref()?.start.elapsed().as_secs_f32() / self.duration;
        if !(t < 1.0) {
            self.anim = None;
            return None;
        }
        let anim = self.anim.as_ref()?;
        let ease = 1.0 - (1.0 - t).powi(3); // ease-out cubic
        Some((anim, anim.lines * (1.0 - ease)))
    }

    /// Content moved by `k` rows (positive = up): new row r was old row r + k, for rows
    /// a..=b. Start sliding it from where it was.
    fn start(&mut self, k: i32, a: usize, b: usize, rows: u16, cols: usize) {
        let last = rows as usize - 1;
        let d = k.unsigned_abs() as usize;
        // The region also covers the rows that scrolled into view
        let (top, bottom) = if k > 0 { (a, (b + d).min(last)) } else { (a.saturating_sub(d), b) };
        // ...and the rows that scrolled out of it slide away just outside it
        let leaving_rows: Vec<i32> = if k > 0 {
            (a as i32 - k..a as i32).collect()
        } else {
            (b as i32 + 1..=b as i32 + d as i32).collect()
        };
        let leaving = leaving_rows
            .into_iter()
            .filter_map(|v| {
                let old = usize::try_from(v + k).ok().filter(|&r| r <= last)?;
                Some((v, self.prev_cells[old * cols..(old + 1) * cols].to_vec()))
            })
            .collect();

        // Scrolling again (same region, same way) before the slide finished: keep going
        // from where it is now instead of jumping
        let remaining = match self.current() {
            Some((prev, lines)) if (prev.top, prev.bottom) == (top as u16, bottom as u16) && lines * k as f32 > 0.0 => lines,
            _ => 0.0,
        };
        let lines = remaining + k as f32;
        // Too far to animate (e.g. output streaming past): just show it
        if lines.abs() > (bottom - top + 1) as f32 {
            self.anim = None;
            return;
        }
        self.anim = Some(Animation { top: top as u16, bottom: bottom as u16, lines, start: Instant::now(), leaving });
    }
}

/// Find the shift k (positive = content moved up) with the longest block of rows a..=b
/// where new[r] == old[r + k], ignoring rows that didn't actually change.
fn detect(old: &[u64], new: &[u64]) -> Option<(i32, usize, usize)> {
    let n = new.len() as i32;
    let mut best: Option<(usize, i32, usize, usize)> = None; // (length, k, a, b)
    for d in 1..n {
        for k in [d, -d] {
            let mut r = 0;
            while r < n {
                // Extend a block of rows that match the old screen shifted by k
                let matches = |r: i32| (0..n).contains(&(r + k)) && new[r as usize] == old[(r + k) as usize];
                if !matches(r) {
                    r += 1;
                    continue;
                }
                let a = r;
                while r < n && matches(r) {
                    r += 1;
                }
                let (a, b) = (a as usize, r as usize - 1);
                // Rows that are the same without shifting (blank lines...) prove nothing
                let moved = (a..=b).filter(|&i| new[i] != old[i]).count();
                let len = b - a + 1;
                if moved >= MIN_ROWS && moved * 2 >= len && best.is_none_or(|(l, ..)| len > l) {
                    best = Some((len, k, a, b));
                }
            }
        }
    }
    best.map(|(_, k, a, b)| (k, a, b))
}

fn row_hash(row: &[Option<vt100::Cell>]) -> u64 {
    let mut h = DefaultHasher::new();
    for cell in row.iter().flatten() {
        cell.contents().hash(&mut h);
        color_key(cell.fgcolor()).hash(&mut h);
        color_key(cell.bgcolor()).hash(&mut h);
        (cell.bold(), cell.italic(), cell.underline(), cell.inverse()).hash(&mut h);
    }
    h.finish()
}

fn color_key(color: vt100::Color) -> u32 {
    match color {
        vt100::Color::Default => 0,
        vt100::Color::Idx(i) => 1 << 24 | i as u32,
        vt100::Color::Rgb(r, g, b) => 2 << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::detect;

    #[test]
    fn scroll_up_under_a_fixed_statusline() {
        // 10 text rows + a statusline (99) that stays put; content moves up 2 rows
        let old: Vec<u64> = (1..=10).chain([99]).collect();
        let new: Vec<u64> = (3..=12).chain([99]).collect();
        assert_eq!(detect(&old, &new), Some((2, 0, 7)));
    }

    #[test]
    fn scroll_down() {
        // Content moves down 3 rows (new rows appear at the top)
        let old: Vec<u64> = (11..=20).collect();
        let new: Vec<u64> = (8..=17).collect();
        assert_eq!(detect(&old, &new), Some((-3, 3, 9)));
    }

    #[test]
    fn half_page_jump() {
        let old: Vec<u64> = (1..=40).collect();
        let new: Vec<u64> = (21..=60).collect();
        assert_eq!(detect(&old, &new), Some((20, 0, 19)));
    }

    #[test]
    fn resizing_stops_the_slide() {
        // A scroll starts a slide; then the grid shrinks (zooming in) before it ends
        let screen = |rows: std::ops::Range<u16>, cols: u16| -> Vec<Option<vt100::Cell>> {
            let mut parser = vt100::Parser::new((rows.len() as u16).try_into().unwrap(), cols.try_into().unwrap(), 0);
            let text: Vec<String> = rows.map(|n| format!("line {n}")).collect();
            parser.process(text.join("\r\n").as_bytes());
            let p = parser.screen();
            let (r, c) = (p.size().0.get(), p.size().1.get());
            (0..r).flat_map(|r| (0..c).map(move |c| (r, c))).map(|(r, c)| p.cell(r, c).cloned()).collect()
        };
        let mut s = super::SmoothScroll { duration: 10.0, ..Default::default() };
        s.update(&screen(0..20, 30), 20, 30);
        s.update(&screen(3..23, 30), 20, 30);
        assert!(s.current().is_some(), "a 3 row scroll should slide");
        s.update(&screen(0..10, 40), 10, 40);
        assert!(s.current().is_none());
    }

    #[test]
    fn edits_and_blank_rows_are_not_scrolls() {
        // One line changed
        let old: Vec<u64> = (1..=10).collect();
        let mut new = old.clone();
        new[4] = 50;
        assert_eq!(detect(&old, &new), None);
        // Mostly blank screen (0) where only one line changed
        let old = vec![0, 0, 0, 0, 0, 0, 7, 0];
        let new = vec![0, 0, 0, 0, 0, 0, 8, 0];
        assert_eq!(detect(&old, &new), None);
    }
}
