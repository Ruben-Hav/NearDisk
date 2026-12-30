//! Starts the real helper process, and has Windows make thumbnails and take finished ones.

use neardisk::helper::{Answer, Helper, Original};
use std::{fs, path::Path, sync::atomic::AtomicBool, time::Duration};

/// A bitmap in a color that depends on `seed`.
fn picture_of(seed: u8) -> Vec<u8> {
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
    let good = file("goed é.bmp", &picture_of(7));
    let bad = file("bad.jpg", b"this is not a picture");
    let last = file("last.bmp", &picture_of(9));

    let mut helper = Helper::start(Path::new(env!("CARGO_BIN_EXE_neardisk"))).unwrap();
    let (minute, go_on) = (Duration::from_secs(60), AtomicBool::new(false));
    let mut make = |path: &str| helper.make(path, minute, &go_on);
    let Answer::Made(picture) = make(&good) else {
        panic!("no thumbnail");
    };
    assert!(picture.starts_with(&[0xFF, 0xD8]), "{:?}", &picture[..8]);
    assert_eq!(make(&bad), Answer::Impossible);
    assert_eq!(make(r"C:\does\not\exist.jpg"), Answer::Impossible);
    assert!(matches!(make(&last), Answer::Made(_)));

    let mut give = |path: &str, picture: &[u8]| {
        let original = Original::at(path).unwrap();
        helper.give(path, original, picture, minute, &go_on)
    };
    assert_eq!(give(&good, &picture), Answer::Known);
    // Windows can't make one for this, so it can only come from here.
    assert_eq!(give(&bad, b"not a picture either"), Answer::Impossible);
    assert_eq!(give(&bad, &picture), Answer::Given);
    assert_eq!(give(&bad, &picture), Answer::Known);
    let Answer::Made(same) = helper.make(&bad, minute, &go_on) else {
        panic!("Windows didn't keep it");
    };
    assert!(same.starts_with(&[0xFF, 0xD8]));

    // A thumbnail of what was there before is never used.
    let bad = file("changed.jpg", b"also not a picture");
    let mut before = Original::at(&bad).unwrap();
    before.written -= 1;
    let answer = helper.give(&bad, before, &picture, minute, &go_on);
    assert_eq!(answer, Answer::Impossible);
    let changed = file("changed.bmp", &picture_of(60));
    let mut before = Original::at(&changed).unwrap();
    before.size += 1;
    helper.give(&changed, before, &picture, minute, &go_on);
    let Answer::Made(own) = helper.make(&changed, minute, &go_on) else {
        panic!("no thumbnail");
    };
    assert!(own != same, "it got the old one");
    drop(helper);
    fs::remove_dir_all(folder).unwrap();
}
