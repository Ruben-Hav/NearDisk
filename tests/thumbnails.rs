//! Starts the real helper process, and has Windows make a thumbnail.

use neardisk::thumbs::{Answer, Helper};
use std::{fs, path::Path, sync::atomic::AtomicBool, time::Duration};

/// A bitmap in a color that depends on `seed`.
fn picture(seed: u8) -> Vec<u8> {
    let (width, height) = (320u32, 200u32);
    let pixels = width * height * 3;
    let mut file = b"BM".to_vec();
    for number in [54 + pixels, 0, 54, 40, width, height, 1 | 24 << 16, 0] {
        file.extend(number.to_le_bytes());
    }
    file.extend([0; 20]);
    file.extend((0..pixels).map(|i| (i % 251) as u8 ^ seed));
    file
}

#[test]
fn makes_thumbnails_and_survives_broken_files() {
    let folder = std::env::temp_dir().join(format!("neardisk-thumbs-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let file = |name: &str, contents: &[u8]| {
        let path = folder.join(name);
        fs::write(&path, contents).unwrap();
        path.to_str().unwrap().to_string()
    };
    let good = file("goed é.bmp", &picture(7));
    let bad = file("bad.jpg", b"this is not a picture");
    let last = file("last.bmp", &picture(9));

    let mut helper = Helper::start(Path::new(env!("CARGO_BIN_EXE_neardisk"))).unwrap();
    let mut ask = |path: &str, patience| helper.ask(path, patience, &AtomicBool::new(false));
    let minute = Duration::from_secs(60);
    assert_eq!(ask(&good, minute), Answer::Made);
    assert_eq!(ask(&bad, minute), Answer::Impossible);
    assert_eq!(ask(r"C:\does\not\exist.jpg", minute), Answer::Impossible);
    assert_eq!(ask(&last, minute), Answer::Made);
    drop(helper);
    fs::remove_dir_all(folder).unwrap();
}
