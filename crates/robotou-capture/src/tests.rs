use super::*;

fn png(width: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, 1);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&[10, 20, 30, 255].repeat(width as usize))
        .unwrap();
    writer.finish().unwrap();
    bytes
}

#[test]
fn selected_pixels_only_and_bad_or_oversized_output_fails_closed() {
    let image = Image::decode(&png(2)).unwrap();
    assert_eq!((image.width, image.height, image.channels), (2, 1, 4));
    assert_eq!(image.pixels(), [10, 20, 30, 255, 10, 20, 30, 255]);
    assert!(matches!(Image::decode(b"invalid"), Err(Error::Failed)));
    assert!(matches!(Image::decode(&png(8193)), Err(Error::TooLarge)));
}

#[test]
fn dropping_request_before_completion_prevents_delivery_and_processing() {
    let (release, wait) = mpsc::channel();
    let (processed, done) = mpsc::channel();
    let request = Request::start(
        move |_| {
            wait.recv().unwrap();
            Image::decode(&png(2))
        },
        move |_| processed.send(()).unwrap(),
    );
    drop(request);
    release.send(()).unwrap();
    assert_eq!(
        done.recv_timeout(Duration::from_secs(3)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
}

#[test]
fn worker_returns_processed_result_or_permission_failure() {
    let request = Request::start(|_| Image::decode(&png(2)), |img| img.width);
    assert_eq!(
        request
            .receive
            .recv_timeout(Duration::from_secs(3))
            .unwrap(),
        Ok(2)
    );
    let request = Request::start(|_| Err(Error::Unavailable), |_| ());
    assert_eq!(
        request
            .receive
            .recv_timeout(Duration::from_secs(3))
            .unwrap(),
        Err(Error::Unavailable)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_noninteractive_helper_is_not_a_user_cancellation() {
    let selection = Selection {
        cancel: Arc::default(),
        deadline: Instant::now() + Duration::from_secs(3),
    };
    assert_eq!(
        selection.run(&mut Command::new("/usr/bin/false"), 128),
        Err(Error::Failed)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sensitive_output_has_room_for_the_whole_limit_and_overflow_probe() {
    let selection = Selection {
        cancel: Arc::default(),
        deadline: Instant::now() + Duration::from_secs(3),
    };
    let mut cmd = Command::new("/usr/bin/head");
    cmd.args(["-c", "65536", "/dev/zero"]);
    let bytes = selection.run(&mut cmd, 262144).unwrap();
    assert!(bytes.capacity() >= 262145);
}

#[cfg(target_os = "linux")]
#[test]
fn helper_cannot_fill_a_pipe_or_outlive_the_deadline() {
    let mut selection = Selection {
        cancel: Arc::default(),
        deadline: Instant::now() + Duration::from_secs(3),
    };
    let mut cmd = Command::new("/usr/bin/head");
    cmd.args(["-c", "262144", "/dev/zero"]);
    assert_eq!(selection.run(&mut cmd, 262144).unwrap().len(), 262144);
    assert_eq!(selection.run(&mut cmd, 100), Err(Error::TooLarge));
    selection.deadline = Instant::now() + Duration::from_millis(60);
    assert_eq!(
        selection.run(Command::new("/usr/bin/sleep").arg("10"), 100),
        Err(Error::TimedOut)
    );
}
