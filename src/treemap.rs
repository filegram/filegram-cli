//! Strip treemap layout, ported from filegram-desktop (without iced).

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// `max(0.1)` keeps empty files at a non-zero area.
pub fn normalize_weight(size_bytes: u64) -> f32 {
    (size_bytes as f32).sqrt().max(0.1)
}

const TARGET_RATIO: f32 = 1.618;

fn aspect_score(width: f32, height: f32) -> f32 {
    let r = width / height;
    (r / TARGET_RATIO).max(TARGET_RATIO / r)
}

fn worst_row_score(heaviest: f32, lightest: f32, sum: f32, area_width: f32, ratio: f32) -> f32 {
    let row_height = sum * ratio / area_width;
    let score = |w: f32| aspect_score(w * ratio / row_height, row_height);
    score(heaviest).max(score(lightest))
}

/// Lays out `weights` inside `area`, rows stacked bottom-up and zigzagged.
/// Rows thinner than `min_row_height` (in `area` units) are merged into the previous row.
/// Returns rectangles in input order.
pub fn layout(weights: &[f32], area: Rect, min_row_height: f32) -> Vec<Rect> {
    let total: f32 = weights.iter().sum();
    if weights.is_empty() || total <= 0.0 || area.width <= 0.0 || area.height <= 0.0 {
        return vec![Rect::new(area.x, area.y, 0.0, 0.0); weights.len()];
    }

    let ratio = area.width * area.height / total;

    let mut rows: Vec<(usize, f32)> = Vec::new();
    let mut row_start = 0;
    while row_start < weights.len() {
        let mut row_min = weights[row_start];
        let mut row_max = row_min;
        let mut sum = row_min;
        let mut row_end = row_start + 1;
        while row_end < weights.len() {
            let next = weights[row_end];
            let current = worst_row_score(row_max, row_min, sum, area.width, ratio);
            let extended = worst_row_score(
                row_max.max(next),
                row_min.min(next),
                sum + next,
                area.width,
                ratio,
            );
            if extended > current {
                break;
            }
            sum += next;
            row_min = row_min.min(next);
            row_max = row_max.max(next);
            row_end += 1;
        }
        rows.push((row_start, sum));
        row_start = row_end;
    }

    while rows.len() > 1 && rows.last().unwrap().1 * ratio / area.width < min_row_height {
        let (_, thin_sum) = rows.pop().unwrap();
        rows.last_mut().unwrap().1 += thin_sum;
    }

    let mut rects = Vec::with_capacity(weights.len());
    let mut bottom = area.y + area.height;
    for (i, &(start, sum)) in rows.iter().enumerate() {
        let end = rows
            .get(i + 1)
            .map_or(weights.len(), |&(next_start, _)| next_start);
        let row_height = sum * ratio / area.width;
        let top = (bottom - row_height).max(area.y);
        let rect_start = rects.len();
        let mut x = area.x;
        for &w in &weights[start..end] {
            let width = (w * ratio / row_height).min(area.x + area.width - x);
            rects.push(Rect::new(x, top, width, bottom - top));
            x += width;
        }
        if i % 2 == 1 {
            for rect in &mut rects[rect_start..] {
                rect.x = 2.0 * area.x + area.width - rect.x - rect.width;
            }
        }
        bottom = top;
    }

    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-3;

    fn area_100x100() -> Rect {
        Rect::new(0.0, 0.0, 100.0, 100.0)
    }

    fn descending(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| normalize_weight((1000 * (n - i)) as u64))
            .collect()
    }

    fn elongation(r: &Rect) -> f32 {
        (r.width / r.height).max(r.height / r.width)
    }

    #[test]
    fn equal_items_in_square_form_two_rows_of_two() {
        let rects = layout(&[1.0, 1.0, 1.0, 1.0], area_100x100(), 20.0);
        for r in &rects {
            assert!((r.width - 50.0).abs() < EPS, "{r:?}");
            assert!((r.height - 50.0).abs() < EPS, "{r:?}");
        }
    }

    #[test]
    fn worst_elongation_is_bounded() {
        let area = Rect::new(0.0, 0.0, 320.0, 200.0);
        let rects = layout(&descending(15), area, 20.0);
        let worst = rects.iter().map(elongation).fold(0.0, f32::max);
        assert!(worst <= 6.0, "worst elongation {worst}");
    }

    #[test]
    fn normalize_is_sqrt_with_floor() {
        assert_eq!(normalize_weight(0), 0.1);
        assert_eq!(normalize_weight(100), 10.0);
        assert_eq!(normalize_weight(4096), 64.0);
    }

    #[test]
    fn rects_do_not_overlap_and_stay_in_bounds() {
        let area = Rect::new(10.0, 20.0, 300.0, 200.0);
        let rects = layout(&descending(25), area, 20.0);
        for (i, a) in rects.iter().enumerate() {
            assert!(a.x >= area.x - EPS && a.y >= area.y - EPS);
            assert!(a.x + a.width <= area.x + area.width + EPS);
            assert!(a.y + a.height <= area.y + area.height + EPS);
            for b in rects.iter().skip(i + 1) {
                let x_overlap = (a.x + a.width).min(b.x + b.width) - a.x.max(b.x);
                let y_overlap = (a.y + a.height).min(b.y + b.height) - a.y.max(b.y);
                assert!(x_overlap < EPS || y_overlap < EPS, "overlap {a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn empty_and_single_input_edge_cases() {
        assert!(layout(&[], area_100x100(), 20.0).is_empty());
        let r = layout(&[42.0], area_100x100(), 20.0);
        assert_eq!(r, vec![Rect::new(0.0, 0.0, 100.0, 100.0)]);
    }
}
