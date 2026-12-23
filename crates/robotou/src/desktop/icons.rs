//! Small, font-independent paths. Coordinates are in a 16x16 design grid.
use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub(super) fn shape(id: &str, w: u32, h: u32) -> Pixmap {
    let mut tile = Pixmap::new(w, h).unwrap();
    if id == "agent" {
        let logo =
            image::load_from_memory(include_bytes!("../../../../assets/icon/robotou-48.png"))
                .expect("bundled logo")
                .resize_exact(w, h, image::imageops::FilterType::Lanczos3)
                .into_rgba8();
        for (dest, src) in tile.pixels_mut().iter_mut().zip(logo.pixels()) {
            let [r, g, b, a] = src.0;
            *dest = tiny_skia::ColorU8::from_rgba(r, g, b, a).premultiply();
        }
        return tile;
    }
    let mut p = PathBuilder::new();
    let mut path = |points: &[(f32, f32)]| {
        for (i, &(x, y)) in points.iter().enumerate() {
            if i == 0 {
                p.move_to(x, y)
            } else {
                p.line_to(x, y)
            }
        }
    };
    let mut weight = 1.4;
    match id {
        "♨" => {
            path(&[(6., 10.), (6., 3.), (8., 1.), (10., 3.), (10., 10.)]);
            path(&[(8., 6.), (8., 12.)]);
            path(&[(12., 4.), (14., 4.)]);
            path(&[(12., 7.), (13., 7.)]);
            p.push_circle(8., 12., 3.);
        }
        "▤" => {
            path(&[
                (1., 10.),
                (4., 3.),
                (12., 3.),
                (15., 10.),
                (15., 14.),
                (1., 14.),
                (1., 10.),
                (15., 10.),
            ]);
            path(&[(11., 12.), (13., 12.)]);
        }
        "mail" | "✉" => {
            path(&[
                (1., 3.),
                (15., 3.),
                (15., 13.),
                (1., 13.),
                (1., 3.),
                (8., 9.),
                (15., 3.),
            ]);
        }
        "otp" | "⚷" => {
            path(&[(3., 7.), (13., 7.), (13., 14.), (3., 14.), (3., 7.)]);
            path(&[(8., 10.), (8., 11.5)]);
            p.move_to(5., 7.);
            p.cubic_to(5., 0., 11., 0., 11., 7.);
        }
        "calendar" => {
            path(&[(2., 3.), (14., 3.), (14., 14.), (2., 14.), (2., 3.)]);
            path(&[(2., 6.), (14., 6.)]);
            for x in [5., 11.] {
                path(&[(x, 1.), (x, 4.)]);
            }
            path(&[(5., 10.), (7., 10.)]);
            path(&[(10., 10.), (11., 10.)]);
        }
        "todo" => {
            path(&[(13., 9.), (13., 14.), (2., 14.), (2., 3.), (10., 3.)]);
            path(&[(5., 8.), (8., 11.), (15., 3.)]);
        }
        "◇" => path(&[(8., 1.), (15., 8.), (8., 15.), (1., 8.), (8., 1.)]),
        "▣" => {
            path(&[(2., 5.), (14., 5.), (14., 14.), (2., 14.), (2., 5.)]);
            path(&[(5., 5.), (5., 2.), (11., 2.), (11., 5.)]);
            path(&[(2., 8.), (8., 10.), (14., 8.)]);
        }
        "⌂" => path(&[
            (1., 8.),
            (8., 2.),
            (15., 8.),
            (13., 8.),
            (13., 14.),
            (3., 14.),
            (3., 8.),
            (1., 8.),
        ]),
        "quark" | "cloud" | "☁" => {
            p.move_to(4., 13.);
            p.cubic_to(0., 13., 0., 7., 4., 7.);
            p.cubic_to(4., 1., 12., 1., 12., 7.);
            p.cubic_to(16., 7., 16., 13., 12., 13.);
            p.close();
        }
        "▦" => {
            path(&[(2., 2.), (14., 2.), (14., 14.), (2., 14.), (2., 2.)]);
            path(&[(2., 6.), (14., 6.)]);
            path(&[(2., 10.), (14., 10.)]);
            path(&[(7., 6.), (7., 14.)]);
        }
        "db" | "⛁" => {
            path(&[(2., 4.), (2., 12.)]);
            path(&[(14., 4.), (14., 12.)]);
            for y in [12., 8., 4.] {
                p.move_to(2., y);
                p.cubic_to(2., y + 3., 14., y + 3., 14., y);
            }
            p.cubic_to(14., 1., 2., 1., 2., 4.);
        }
        "settings" | "⚙" => {
            for (y, x) in [(3., 6.), (8., 11.), (13., 5.)] {
                p.move_to(1., y);
                p.line_to(x - 1.6, y);
                p.move_to(x + 1.6, y);
                p.line_to(15., y);
                p.push_circle(x, y, 1.6);
            }
        }
        "history" | "git" | "⚑" => {
            path(&[(4., 5.), (4., 11.)]);
            path(&[(4., 9.), (9., 9.), (12., 6.), (12., 5.)]);
            for (x, y) in [(4., 3.), (4., 13.), (12., 3.)] {
                p.push_circle(x, y, 2.);
            }
        }
        "🗁" | "🗀" | "files" => {
            path(&[
                (1., 13.),
                (1., 3.),
                (6., 3.),
                (8., 5.),
                (14., 5.),
                (14., 8.),
            ]);
            path(&[(1., 13.), (3., 7.), (15., 7.), (13., 13.), (1., 13.)]);
        }
        "✎" => {
            path(&[(5., 4.), (1., 8.), (5., 12.)]);
            path(&[(11., 4.), (15., 8.), (11., 12.)]);
            path(&[(9., 2.), (7., 14.)]);
        }
        "◰" => {
            path(&[(1., 2.), (15., 2.), (15., 14.), (1., 14.), (1., 2.)]);
            path(&[(1., 12.), (6., 7.), (10., 11.), (12., 9.), (15., 12.)]);
            p.push_circle(11., 5.5, 1.);
        }
        "term" => {
            path(&[(2., 3.), (7., 8.), (2., 13.)]);
            path(&[(8., 13.), (14., 13.)]);
        }
        "│" | "─" | "├" | "┤" | "╮" | "╭" | "╯" | "╰" => {
            weight = 2.1;
            match id {
                "│" => path(&[(8., 0.), (8., 16.)]),
                "─" => path(&[(0., 8.), (16., 8.)]),
                "├" | "┤" => {
                    path(&[(8., 0.), (8., 16.)]);
                    path(&[(8., 8.), (if id == "├" { 16. } else { 0. }, 8.)]);
                }
                _ => {
                    p.move_to(if matches!(id, "╮" | "╯") { 0. } else { 16. }, 8.);
                    p.quad_to(8., 8., 8., if matches!(id, "╮" | "╭") { 16. } else { 0. });
                }
            }
        }
        _ => {
            path(&[
                (3., 1.),
                (10., 1.),
                (13., 4.),
                (13., 15.),
                (3., 15.),
                (3., 1.),
            ]);
            path(&[(6., 7.), (10., 7.)]);
            path(&[(6., 10.), (10., 10.)]);
        }
    }
    let mut ink = Paint::default();
    ink.set_color_rgba8(255, 255, 255, 255);
    let transform = Transform::from_scale(w as f32 / 16., h as f32 / 16.);
    let stroke = Stroke {
        width: weight,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    };
    if let Some(path) = p.finish() {
        tile.stroke_path(&path, &ink, &stroke, transform, None);
    }
    tile
}
