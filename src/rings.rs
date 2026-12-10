use std::f64::consts::TAU;

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Color,
    widgets::Widget,
};

use crate::scan::Scan;

const PALETTE: [[u8; 4]; 6] = [
    [37, 45, 80, 123],
    [172, 214, 221, 229],
    [127, 163, 176, 219],
    [28, 70, 113, 156],
    [124, 160, 203, 210],
    [26, 33, 75, 111],
];
const QUADRANTS: [&str; 16] = [
    " ", "▘", "▝", "▀", "▖", "▌", "▞", "▛", "▗", "▚", "▐", "▜", "▄", "▙", "▟", "█",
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
    family: usize,
    color: Color,
}

fn bands(scan: &Scan, centre: usize, depth: usize, min_angle: f64) -> Vec<Vec<Sector>> {
    let mut bands = vec![vec![Sector {
        id: centre,
        start: 0.0,
        stop: TAU,
        family: 0,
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
                let (family, sibling) = if level == 1 {
                    (index % PALETTE.len(), index / PALETTE.len())
                } else {
                    (parent.family, index)
                };
                let shade = (level + sibling) % 4;
                next.push(Sector {
                    id,
                    start,
                    stop,
                    family,
                    color: Color::Indexed(PALETTE[family][shade]),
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

struct Chart {
    area: Rect,
    hole: f64,
    thickness: f64,
    min_angle: f64,
    bands: Vec<Vec<Sector>>,
}

impl Chart {
    fn new(scan: &Scan, centre: usize, area: Rect) -> Option<Self> {
        // shortcut: assumes 2:1 terminal cells, adjust if terminals expose usable cell dimensions.
        let radius = f64::from(area.width.min(area.height.saturating_mul(2))) / 2.0;
        if radius < 3.0 {
            return None;
        }
        let depth = ((radius / 2.4) as usize).clamp(1, 9);
        let min_angle = 0.65 / radius;
        let bands = bands(scan, centre, depth, min_angle);
        let hole = radius * 0.18;
        let thickness = (radius - hole) / bands.len().max(depth.min(3)) as f64;
        Some(Self {
            area,
            hole,
            thickness,
            min_angle,
            bands,
        })
    }

    fn sample(&self, x: f64, y: f64) -> Option<Sector> {
        let r = x.hypot(y);
        if r < self.hole {
            return None;
        }
        let band = (r - self.hole) / self.thickness;
        if (1.0 - band.fract()) * self.thickness < 0.4 {
            return None;
        }
        let ring = self.bands.get(band as usize)?;
        let angle = y.atan2(x).rem_euclid(TAU);
        let sector = *ring.get(ring.partition_point(|sector| sector.stop <= angle))?;
        let gap = if band < 1.0 {
            0.0
        } else {
            self.min_angle / 4.0
        };
        (angle >= sector.start + gap && angle <= sector.stop - gap).then_some(sector)
    }

    fn pixels(&self, position: Position) -> [Option<Sector>; 4] {
        let x = f64::from(position.x - self.area.x) - f64::from(self.area.width) / 2.0;
        let y = f64::from(position.y - self.area.y) * 2.0 - f64::from(self.area.height);
        [
            self.sample(x + 0.25, y + 0.5),
            self.sample(x + 0.75, y + 0.5),
            self.sample(x + 0.25, y + 1.5),
            self.sample(x + 0.75, y + 1.5),
        ]
    }
}

fn dominant(pixels: &[Option<Sector>; 4], exclude: Option<usize>) -> Option<Sector> {
    pixels
        .iter()
        .flatten()
        .copied()
        .filter(|sector| Some(sector.id) != exclude)
        .max_by_key(|sector| {
            pixels
                .iter()
                .flatten()
                .filter(|pixel| pixel.id == sector.id)
                .count()
        })
}

pub fn hit(scan: &Scan, centre: usize, area: Rect, position: Position) -> Option<usize> {
    if !area.contains(position) {
        return None;
    }
    let chart = Chart::new(scan, centre, area)?;
    dominant(&chart.pixels(position), None).map(|sector| sector.id)
}

impl Widget for Rings<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let Some(chart) = Chart::new(self.scan, self.centre, area) else {
            return;
        };
        let color = |sector: Sector| {
            if sector.id == self.selected {
                Color::White
            } else {
                sector.color
            }
        };
        for position in area.positions() {
            let pixels = chart.pixels(position);
            let Some(sector) = dominant(&pixels, None) else {
                continue;
            };
            let bg = if pixels.iter().all(Option::is_some) {
                dominant(&pixels, Some(sector.id)).map_or(Color::Reset, color)
            } else {
                Color::Reset
            };
            // shortcut: a terminal cell has only two colors; the largest sector wins at boundaries.
            let mask = pixels.iter().enumerate().fold(0, |mask, (i, pixel)| {
                mask | (usize::from(pixel.is_some_and(|pixel| pixel.id == sector.id)) << i)
            });
            if let Some(cell) = buf.cell_mut(position) {
                cell.set_symbol(QUADRANTS[mask])
                    .set_fg(color(sector))
                    .set_bg(bg);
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
        let node = |bytes, children| {
            let mut folder = Folder::default();
            folder.bytes = bytes;
            folder.children = children;
            folder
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

        let area = Rect::new(0, 0, 40, 20);
        assert_eq!(hit(&scan, 0, area, Position::new(20, 10)), None);
        assert_eq!(hit(&scan, 0, area, Position::new(31, 11)), Some(1));
        assert_eq!(hit(&scan, 0, area, Position::new(8, 9)), Some(2));
        let child = Position::new(36, 11);
        assert_eq!(hit(&scan, 0, area, child), Some(3));
        let mut buffer = Buffer::empty(area);
        Rings {
            scan: &scan,
            centre: 0,
            selected: 3,
        }
        .render(area, &mut buffer);
        assert_eq!(buffer.cell(child).unwrap().fg, Color::White);
    }
}
