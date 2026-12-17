use super::{Command, Error, Image, Selection, MAX_BYTES};

fn present(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|value| !value.is_empty())
}

pub(super) fn capture(selection: &Selection) -> Result<Image, Error> {
    // Never fall back to the Xwayland root (or a whole display) on denial.
    let mut cmd = if present("WAYLAND_DISPLAY")
        || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
    {
        let mut slurp = Command::new("/usr/bin/slurp");
        slurp.current_dir("/").args(["-f", "%x,%y %wx%h"]);
        let region = selection.run(&mut slurp, 128)?;
        let geometry = std::str::from_utf8(&region)
            .map_err(|_| Error::Failed)?
            .trim();
        grim(geometry)?
    } else if present("DISPLAY") {
        let mut cmd = Command::new("/usr/bin/maim");
        cmd.args(["--select", "--hidecursor", "--format=png"]);
        cmd
    } else {
        return Err(Error::Unavailable);
    };
    let bytes = selection.run(cmd.current_dir("/"), MAX_BYTES)?;
    Image::decode(&bytes)
}

fn grim(geometry: &str) -> Result<Command, Error> {
    validate(geometry)?;
    let mut cmd = Command::new("/usr/bin/grim");
    // slurp uses logical coordinates. Do not let the output scale enlarge them.
    cmd.args(["-g", geometry, "-s", "1", "-t", "png", "-"]);
    Ok(cmd)
}

#[test]
fn wayland_capture_respects_the_validated_size_on_hidpi_displays() {
    let command = grim("-200,0 2048x1100").unwrap();
    let args: Vec<_> = command.get_args().collect();
    assert!(args.windows(2).any(|pair| pair == ["-s", "1"]));
    assert!(args
        .windows(2)
        .any(|pair| pair == ["-g", "-200,0 2048x1100"]));
}

fn validate(geometry: &str) -> Result<(), Error> {
    let (origin, size) = geometry.split_once(' ').ok_or(Error::Failed)?;
    let (x, y) = origin.split_once(',').ok_or(Error::Failed)?;
    let (w, h) = size.split_once('x').ok_or(Error::Failed)?;
    for coordinate in [x, y] {
        coordinate.parse::<i32>().map_err(|_| Error::Failed)?;
    }
    let w = w.parse::<u32>().map_err(|_| Error::Failed)?;
    let h = h.parse::<u32>().map_err(|_| Error::Failed)?;
    if w == 0 || h == 0 {
        return Err(Error::Cancelled);
    }
    if w.max(h) > 8192 || w * h > (MAX_BYTES / 4) as u32 {
        return Err(Error::TooLarge);
    }
    Ok(())
}

#[test]
fn only_bounded_regions_including_negative_origins_are_accepted() {
    assert_eq!(validate("-1200,-50 800x600"), Ok(()));
    assert_eq!(validate("0,0 0x100"), Err(Error::Cancelled));
    assert_eq!(validate("0,0 8192x8192"), Err(Error::TooLarge));
    assert_eq!(validate("0,0 4294967295x2"), Err(Error::TooLarge));
    for invalid in ["", "-o output", "0,0 800x-1", "0,0 1x2 -"] {
        assert_eq!(validate(invalid), Err(Error::Failed));
    }
}
