//! Octants: the page drawn with Unicode block octants, 2×4 dots a cell in two colours, for
//! terminals without image graphics. Four times the detail of half blocks (1×2 dots), and it
//! needs nothing set up. VTE (GNOME Terminal and the like) draws these characters itself since
//! 0.80; elsewhere the font must have them (Unicode 16), so `[browser] graphics = "octants"`
//! names them.

use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use ratatui::style::Color;

/// The character for each pattern of lit dots: bit `2 * row + column` (row 0 at the top,
/// column 0 on the left) is lit. The octants of U+1CD00, and the older block characters for the
/// patterns those leave out (blank, full, halves, quadrants, quarters).
const GLYPHS: [char; 256] = [
    '\u{20}',
    '\u{1CEA8}',
    '\u{1CEAB}',
    '\u{1FB82}',
    '\u{1CD00}',
    '\u{2598}',
    '\u{1CD01}',
    '\u{1CD02}',
    '\u{1CD03}',
    '\u{1CD04}',
    '\u{259D}',
    '\u{1CD05}',
    '\u{1CD06}',
    '\u{1CD07}',
    '\u{1CD08}',
    '\u{2580}',
    '\u{1CD09}',
    '\u{1CD0A}',
    '\u{1CD0B}',
    '\u{1CD0C}',
    '\u{1FBE6}',
    '\u{1CD0D}',
    '\u{1CD0E}',
    '\u{1CD0F}',
    '\u{1CD10}',
    '\u{1CD11}',
    '\u{1CD12}',
    '\u{1CD13}',
    '\u{1CD14}',
    '\u{1CD15}',
    '\u{1CD16}',
    '\u{1CD17}',
    '\u{1CD18}',
    '\u{1CD19}',
    '\u{1CD1A}',
    '\u{1CD1B}',
    '\u{1CD1C}',
    '\u{1CD1D}',
    '\u{1CD1E}',
    '\u{1CD1F}',
    '\u{1FBE7}',
    '\u{1CD20}',
    '\u{1CD21}',
    '\u{1CD22}',
    '\u{1CD23}',
    '\u{1CD24}',
    '\u{1CD25}',
    '\u{1CD26}',
    '\u{1CD27}',
    '\u{1CD28}',
    '\u{1CD29}',
    '\u{1CD2A}',
    '\u{1CD2B}',
    '\u{1CD2C}',
    '\u{1CD2D}',
    '\u{1CD2E}',
    '\u{1CD2F}',
    '\u{1CD30}',
    '\u{1CD31}',
    '\u{1CD32}',
    '\u{1CD33}',
    '\u{1CD34}',
    '\u{1CD35}',
    '\u{1FB85}',
    '\u{1CEA3}',
    '\u{1CD36}',
    '\u{1CD37}',
    '\u{1CD38}',
    '\u{1CD39}',
    '\u{1CD3A}',
    '\u{1CD3B}',
    '\u{1CD3C}',
    '\u{1CD3D}',
    '\u{1CD3E}',
    '\u{1CD3F}',
    '\u{1CD40}',
    '\u{1CD41}',
    '\u{1CD42}',
    '\u{1CD43}',
    '\u{1CD44}',
    '\u{2596}',
    '\u{1CD45}',
    '\u{1CD46}',
    '\u{1CD47}',
    '\u{1CD48}',
    '\u{258C}',
    '\u{1CD49}',
    '\u{1CD4A}',
    '\u{1CD4B}',
    '\u{1CD4C}',
    '\u{259E}',
    '\u{1CD4D}',
    '\u{1CD4E}',
    '\u{1CD4F}',
    '\u{1CD50}',
    '\u{259B}',
    '\u{1CD51}',
    '\u{1CD52}',
    '\u{1CD53}',
    '\u{1CD54}',
    '\u{1CD55}',
    '\u{1CD56}',
    '\u{1CD57}',
    '\u{1CD58}',
    '\u{1CD59}',
    '\u{1CD5A}',
    '\u{1CD5B}',
    '\u{1CD5C}',
    '\u{1CD5D}',
    '\u{1CD5E}',
    '\u{1CD5F}',
    '\u{1CD60}',
    '\u{1CD61}',
    '\u{1CD62}',
    '\u{1CD63}',
    '\u{1CD64}',
    '\u{1CD65}',
    '\u{1CD66}',
    '\u{1CD67}',
    '\u{1CD68}',
    '\u{1CD69}',
    '\u{1CD6A}',
    '\u{1CD6B}',
    '\u{1CD6C}',
    '\u{1CD6D}',
    '\u{1CD6E}',
    '\u{1CD6F}',
    '\u{1CD70}',
    '\u{1CEA0}',
    '\u{1CD71}',
    '\u{1CD72}',
    '\u{1CD73}',
    '\u{1CD74}',
    '\u{1CD75}',
    '\u{1CD76}',
    '\u{1CD77}',
    '\u{1CD78}',
    '\u{1CD79}',
    '\u{1CD7A}',
    '\u{1CD7B}',
    '\u{1CD7C}',
    '\u{1CD7D}',
    '\u{1CD7E}',
    '\u{1CD7F}',
    '\u{1CD80}',
    '\u{1CD81}',
    '\u{1CD82}',
    '\u{1CD83}',
    '\u{1CD84}',
    '\u{1CD85}',
    '\u{1CD86}',
    '\u{1CD87}',
    '\u{1CD88}',
    '\u{1CD89}',
    '\u{1CD8A}',
    '\u{1CD8B}',
    '\u{1CD8C}',
    '\u{1CD8D}',
    '\u{1CD8E}',
    '\u{1CD8F}',
    '\u{2597}',
    '\u{1CD90}',
    '\u{1CD91}',
    '\u{1CD92}',
    '\u{1CD93}',
    '\u{259A}',
    '\u{1CD94}',
    '\u{1CD95}',
    '\u{1CD96}',
    '\u{1CD97}',
    '\u{2590}',
    '\u{1CD98}',
    '\u{1CD99}',
    '\u{1CD9A}',
    '\u{1CD9B}',
    '\u{259C}',
    '\u{1CD9C}',
    '\u{1CD9D}',
    '\u{1CD9E}',
    '\u{1CD9F}',
    '\u{1CDA0}',
    '\u{1CDA1}',
    '\u{1CDA2}',
    '\u{1CDA3}',
    '\u{1CDA4}',
    '\u{1CDA5}',
    '\u{1CDA6}',
    '\u{1CDA7}',
    '\u{1CDA8}',
    '\u{1CDA9}',
    '\u{1CDAA}',
    '\u{1CDAB}',
    '\u{2582}',
    '\u{1CDAC}',
    '\u{1CDAD}',
    '\u{1CDAE}',
    '\u{1CDAF}',
    '\u{1CDB0}',
    '\u{1CDB1}',
    '\u{1CDB2}',
    '\u{1CDB3}',
    '\u{1CDB4}',
    '\u{1CDB5}',
    '\u{1CDB6}',
    '\u{1CDB7}',
    '\u{1CDB8}',
    '\u{1CDB9}',
    '\u{1CDBA}',
    '\u{1CDBB}',
    '\u{1CDBC}',
    '\u{1CDBD}',
    '\u{1CDBE}',
    '\u{1CDBF}',
    '\u{1CDC0}',
    '\u{1CDC1}',
    '\u{1CDC2}',
    '\u{1CDC3}',
    '\u{1CDC4}',
    '\u{1CDC5}',
    '\u{1CDC6}',
    '\u{1CDC7}',
    '\u{1CDC8}',
    '\u{1CDC9}',
    '\u{1CDCA}',
    '\u{1CDCB}',
    '\u{1CDCC}',
    '\u{1CDCD}',
    '\u{1CDCE}',
    '\u{1CDCF}',
    '\u{1CDD0}',
    '\u{1CDD1}',
    '\u{1CDD2}',
    '\u{1CDD3}',
    '\u{1CDD4}',
    '\u{1CDD5}',
    '\u{1CDD6}',
    '\u{1CDD7}',
    '\u{1CDD8}',
    '\u{1CDD9}',
    '\u{1CDDA}',
    '\u{2584}',
    '\u{1CDDB}',
    '\u{1CDDC}',
    '\u{1CDDD}',
    '\u{1CDDE}',
    '\u{2599}',
    '\u{1CDDF}',
    '\u{1CDE0}',
    '\u{1CDE1}',
    '\u{1CDE2}',
    '\u{259F}',
    '\u{1CDE3}',
    '\u{2586}',
    '\u{1CDE4}',
    '\u{1CDE5}',
    '\u{2588}',
];

/// A frame made into cells: per cell its character and the colours of lit and unlit dots.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Octants {
    size: Size,
    cells: Vec<(char, Color, Color)>,
}

impl Octants {
    /// `image` fitted (keeping its shape) into at most `size` cells, 2×4 dots each.
    pub(super) fn new(image: &DynamicImage, size: Size, cell: (u16, u16)) -> Octants {
        // Keep the page's shape as the terminal shows it: a cell is `cell` pixels.
        let (cell_w, cell_h) = (f64::from(cell.0.max(1)), f64::from(cell.1.max(1)));
        let box_w = f64::from(size.width) * cell_w;
        let box_h = f64::from(size.height) * cell_h;
        let scale = (box_w / f64::from(image.width())).min(box_h / f64::from(image.height()));
        let columns = ((f64::from(image.width()) * scale / cell_w).floor() as u16)
            .clamp(1, size.width.max(1));
        let rows = ((f64::from(image.height()) * scale / cell_h).floor() as u16)
            .clamp(1, size.height.max(1));
        let dots = image
            .resize_exact(
                u32::from(columns) * 2,
                u32::from(rows) * 4,
                FilterType::Triangle,
            )
            .to_rgb8();
        let cells = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| (column, row)))
            .map(|(column, row)| cell_of(&dots, u32::from(column) * 2, u32::from(row) * 4))
            .collect();
        Octants {
            size: Size::new(columns, rows),
            cells,
        }
    }

    #[cfg(test)]
    pub(super) fn size(&self) -> Size {
        self.size
    }

    /// Draws the cells from the top left of `area`, clipped to it.
    pub(super) fn render(&self, area: Rect, buf: &mut Buffer) {
        let width = usize::from(self.size.width);
        for (index, (glyph, lit, unlit)) in self.cells.iter().enumerate() {
            let (column, row) = ((index % width) as u16, (index / width) as u16);
            if column >= area.width || row >= area.height {
                continue;
            }
            let cell = &mut buf[(area.x + column, area.y + row)];
            cell.set_char(*glyph).set_fg(*lit).set_bg(*unlit);
        }
    }
}

/// The cell whose 2×4 dots start at (`x`, `y`): the dots brighter than their mean are lit, the
/// rest not; each side gets its average colour.
fn cell_of(dots: &RgbImage, x: u32, y: u32) -> (char, Color, Color) {
    let mut pixels = [[0u8; 3]; 8];
    for (bit, pixel) in pixels.iter_mut().enumerate() {
        let (dx, dy) = (bit as u32 % 2, bit as u32 / 2);
        *pixel = dots.get_pixel(x + dx, y + dy).0;
    }
    let light = |p: &[u8; 3]| 299 * u32::from(p[0]) + 587 * u32::from(p[1]) + 114 * u32::from(p[2]);
    let mean = pixels.iter().map(light).sum::<u32>() / 8;
    let mut mask = 0u8;
    for (bit, pixel) in pixels.iter().enumerate() {
        if light(pixel) > mean {
            mask |= 1 << bit;
        }
    }
    let average = |lit: bool| {
        let chosen: Vec<&[u8; 3]> = pixels
            .iter()
            .enumerate()
            .filter(|(bit, _)| (mask >> bit & 1 == 1) == lit)
            .map(|(_, p)| p)
            .collect();
        let n = chosen.len().max(1) as u32;
        let sum = |i: usize| (chosen.iter().map(|p| u32::from(p[i])).sum::<u32>() / n) as u8;
        Color::Rgb(sum(0), sum(1), sum(2))
    };
    let unlit = average(false);
    // All dots alike: a blank cell in their colour.
    let lit = if mask == 0 { unlit } else { average(true) };
    (GLYPHS[usize::from(mask)], lit, unlit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn every_pattern_has_its_own_character() {
        let mut seen: Vec<char> = GLYPHS.to_vec();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 256);
        assert_eq!(GLYPHS[0], ' ');
        assert_eq!(GLYPHS[0xFF], '█');
        assert_eq!(GLYPHS[0x0F], '▀', "the top two rows");
        assert_eq!(GLYPHS[0x55], '▌', "the left column");
        assert_eq!(GLYPHS[0x01], '\u{1CEA8}', "the top left dot");
        assert_eq!(GLYPHS[0x04], '\u{1CD00}', "BLOCK OCTANT-3");
    }

    #[test]
    fn a_cell_splits_its_dots_into_light_and_dark() {
        // Top left dot white, the rest black.
        let mut dots = RgbImage::from_pixel(2, 4, Rgb([0, 0, 0]));
        dots.put_pixel(0, 0, Rgb([255, 255, 255]));
        assert_eq!(
            cell_of(&dots, 0, 0),
            ('\u{1CEA8}', Color::Rgb(255, 255, 255), Color::Rgb(0, 0, 0))
        );
        let flat = RgbImage::from_pixel(2, 4, Rgb([10, 20, 30]));
        assert_eq!(
            cell_of(&flat, 0, 0),
            (' ', Color::Rgb(10, 20, 30), Color::Rgb(10, 20, 30))
        );
    }

    #[test]
    fn the_image_keeps_its_shape_and_fits_the_area() {
        // 1000×500 into 50×50 cells of 10×20 pixels (500×1000): 50 cells wide, 12 rows.
        let image = DynamicImage::ImageRgb8(RgbImage::new(1000, 500));
        let octants = Octants::new(&image, Size::new(50, 50), (10, 20));
        assert_eq!(octants.size(), Size::new(50, 12));
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 3));
        octants.render(Rect::new(0, 0, 10, 3), &mut buf);
        assert_eq!(
            buf[(9, 2)].bg,
            Color::Rgb(0, 0, 0),
            "clipped, never past the area"
        );
    }
}
