//! No PDF bytes are put in argv or exposed to WebKit. Use the system
//! Poppler tools with an anonymous input file and bounded output.
use super::*;
use std::{
    io::{self, Seek, Write},
    process::{Command, Stdio},
};

fn convert(tool: &str, args: &[&str], input: &mut std::fs::File, limit: u64) -> Result<Vec<u8>> {
    input.rewind()?;
    let mut child = Command::new(tool)
        .args(args)
        .arg("-")
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(input.try_clone()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut data = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut data)?;
    ensure!(child.wait()?.success() && data.len() as u64 <= limit);
    Ok(data)
}

pub(super) fn render(data: Vec<u8>, width: u32, page: u32) -> Result<()> {
    let mut input = tempfile::tempfile()?;
    input.write_all(&data)?;
    let number = page.to_string();
    let info = convert(
        "/usr/bin/pdfinfo",
        &["-f", &number, "-l", &number],
        &mut input,
        1 << 20,
    )?;
    let mut pages = 0u32;
    let mut longest = width;
    for line in String::from_utf8_lossy(&info).lines() {
        if let Some(value) = line.strip_prefix("Pages:") {
            pages = value.trim().parse()?;
        }
        if let ["Page", _, "size:", w, "x", h, ..] =
            line.split_whitespace().collect::<Vec<_>>().as_slice()
        {
            let (w, h) = (w.parse::<f64>()?, h.parse::<f64>()?);
            ensure!(w > 0.0 && h > 0.0);
            longest = (f64::from(width) * w.max(h) / w).round() as u32;
        }
    }
    ensure!(page <= pages);
    // Poppler's Cairo backend preserves the difference between unpainted
    // paper and an intentionally white figure. Older installs may only have PPM.
    if std::path::Path::new("/usr/bin/pdftocairo").is_file() {
        let png = convert(
            "/usr/bin/pdftocairo",
            &[
                "-png",
                "-transp",
                "-f",
                &number,
                "-l",
                &number,
                "-singlefile",
                "-scale-to",
                &longest.clamp(64, 3900).to_string(),
                "-",
            ],
            &mut input,
            (5 * MAX_PIXELS) as u64,
        )?;
        let mut reader =
            image::ImageReader::with_format(io::Cursor::new(png), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(4000);
        limits.max_image_height = Some(4000);
        reader.limits(limits);
        let rgba = reader.decode()?.into_rgba8();
        let (width, height) = rgba.dimensions();
        let mut output = io::BufWriter::new(io::stdout().lock());
        writeln!(
            output,
            "{}",
            serde_json::json!({"width":width,"height":height,"pages":pages})
        )?;
        output.write_all(&rgba)?;
        output.flush()?;
        return Ok(());
    }
    let ppm = convert(
        "/usr/bin/pdftoppm",
        &[
            "-f",
            &number,
            "-l",
            &number,
            "-singlefile",
            "-scale-to",
            &longest.clamp(64, 3900).to_string(),
        ],
        &mut input,
        (3 * MAX_PIXELS + 128) as u64,
    )?;
    write_page(&ppm, pages, io::BufWriter::new(io::stdout().lock()))
}

fn write_page(ppm: &[u8], pages: u32, mut output: impl Write) -> Result<()> {
    let mut lines = ppm.splitn(4, |b| *b == b'\n');
    ensure!(lines.next() == Some(b"P6".as_slice()));
    let dims = std::str::from_utf8(lines.next().context("missing dimensions")?)?;
    let (w, h) = dims.split_once(' ').context("invalid dimensions")?;
    let (width, height) = (w.parse::<usize>()?, h.parse::<usize>()?);
    ensure!(width > 0 && height > 0 && width.checked_mul(height).is_some_and(|n| n <= MAX_PIXELS));
    ensure!(lines.next() == Some(b"255".as_slice()));
    let rgb = lines.next().context("missing pixels")?;
    ensure!(rgb.len() == width * height * 3);
    writeln!(
        output,
        "{}",
        serde_json::json!({"width":width,"height":height,"pages":pages})
    )?;
    let mut row = vec![255; width * 4];
    for line in rgb.chunks_exact(width * 3) {
        for (dst, src) in row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(line.as_chunks::<3>().0)
        {
            dst[..3].copy_from_slice(src);
        }
        output.write_all(&row)?;
    }
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_requires_exact_size_and_preserves_rgb_and_alpha() {
        let mut out = Vec::new();
        write_page(b"P6\n2 1\n255\n\x0a\xff\x00\x01\x02\x03", 3, &mut out).unwrap();
        let split = out.iter().position(|b| *b == b'\n').unwrap();
        assert_eq!(&out[split + 1..], &[10, 255, 0, 255, 1, 2, 3, 255]);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out[..split]).unwrap()["pages"],
            3
        );
        for data in [
            b"P6\n1 1\n255\nAB".as_slice(),
            b"P6\n5000 5000\n255\n",
            b"P6\n1 1\n255\nABCD",
        ] {
            assert!(write_page(data, 1, io::sink()).is_err());
        }
    }
}
