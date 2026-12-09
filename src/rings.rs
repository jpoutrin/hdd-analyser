use std::f64::consts::TAU;

use ratatui::{buffer::Buffer, layout::Rect, style::Color, widgets::Widget};

use crate::scan::Scan;

const PALETTE: [Color; 6] = [
    Color::Cyan,
    Color::Yellow,
    Color::Magenta,
    Color::Green,
    Color::LightRed,
    Color::LightBlue,
];

pub struct Rings<'a> {
    pub scan: &'a Scan,
    pub centre: usize,
    pub selected: usize,
}

#[derive(Clone, Copy)]
struct Sector {
    id: usize,
    start: f64,
    stop: f64,
    color: Color,
}

fn bands(scan: &Scan, centre: usize, depth: usize, min_angle: f64) -> Vec<Vec<Sector>> {
    let mut bands = vec![vec![Sector {
        id: centre,
        start: 0.0,
        stop: TAU,
        color: Color::DarkGray,
    }]];
    for level in 1..depth {
        let mut next = Vec::new();
        for &parent in &bands[level - 1] {
            let node = &scan.folders[parent.id];
            if node.bytes == 0 {
                continue;
            }
            let mut start = parent.start;
            for (index, &id) in node.children.iter().enumerate() {
                let stop = start
                    + (parent.stop - parent.start) * scan.folders[id].bytes as f64
                        / node.bytes as f64;
                if stop - start < min_angle {
                    break;
                }
                let color = if level == 1 {
                    PALETTE[index % PALETTE.len()]
                } else {
                    parent.color
                };
                next.push(Sector {
                    id,
                    start,
                    stop,
                    color,
                });
                start = stop;
            }
        }
        if next.is_empty() {
            break;
        }
        bands.push(next);
    }
    bands
}

impl Widget for Rings<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let radius = f64::from(area.width.min(area.height.saturating_mul(2))) / 2.0;
        if radius < 3.0 {
            return;
        }
        let depth = ((radius / 3.0) as usize).clamp(1, 6);
        let min_angle = 1.0 / radius;
        let bands = bands(self.scan, self.centre, depth, min_angle);
        let hole = radius * 0.18;
        let thickness = (radius - hole) / depth as f64;
        let center_x = f64::from(area.width) / 2.0;
        let center_y = f64::from(area.height);
        let sample = |x: f64, y: f64| {
            let r = x.hypot(y);
            if r < hole {
                return None;
            }
            let band = (r - hole) / thickness;
            if band.fract() > 0.85 {
                return None;
            }
            let ring = bands.get(band as usize)?;
            let angle = y.atan2(x).rem_euclid(TAU);
            let sector = ring.get(ring.partition_point(|sector| sector.stop <= angle))?;
            let gap = if band < 1.0 { 0.0 } else { min_angle / 4.0 };
            if angle < sector.start + gap || angle > sector.stop - gap {
                return None;
            }
            Some(if sector.id == self.selected {
                Color::White
            } else {
                sector.color
            })
        };
        for y in 0..area.height {
            for x in 0..area.width {
                let dx = f64::from(x) + 0.5 - center_x;
                let dy = f64::from(y) * 2.0 + 0.5 - center_y;
                let (symbol, fg, bg) = match (sample(dx, dy), sample(dx, dy + 1.0)) {
                    (Some(top), bottom) => ("▀", top, bottom.unwrap_or(Color::Reset)),
                    (None, Some(bottom)) => ("▄", bottom, Color::Reset),
                    (None, None) => continue,
                };
                if let Some(cell) = buf.cell_mut((area.x + x, area.y + y)) {
                    cell.set_symbol(symbol).set_fg(fg).set_bg(bg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::Folder;

    #[test]
    fn children_use_their_share_of_the_parent_including_space_for_direct_files() {
        let node = |bytes, children| Folder {
            name: String::new(),
            path: None,
            parent: None,
            children,
            bytes,
        };
        let scan = Scan {
            folders: vec![
                node(100, vec![1, 2]),
                node(50, vec![3]),
                node(25, vec![]),
                node(25, vec![]),
            ],
            skipped: 0,
        };
        let rings = bands(&scan, 0, 3, 0.01);
        assert_eq!(rings[1][0].stop, TAU / 2.0);
        assert_eq!(rings[1][1].stop, TAU * 0.75);
        assert_eq!(rings[2][0].stop, TAU / 4.0);
    }
}
