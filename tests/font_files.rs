use foliwarp::AssetBundle;
use std::fs;

// A decoder fixture, not a typesettable font. One synthetic 'head' table
// in an uncompressed 32 KiB Brotli block, with no third-party font data.
fn sample(value: u8) -> Vec<u8> {
    let mut data = vec![0; 48];
    data[..8].copy_from_slice(b"wOF2\x00\x01\x00\x00");
    data[8..12].copy_from_slice(&32824u32.to_be_bytes());
    data[12..14].copy_from_slice(&1u16.to_be_bytes());
    data[16..20].copy_from_slice(&32796u32.to_be_bytes());
    data[20..24].copy_from_slice(&32772u32.to_be_bytes());
    data.extend_from_slice(&[1, 0x82, 0x80, 0x00]); // head, Base128 length
    data.extend_from_slice(&[0x8b, 0xff, 0xbf]);
    data.extend(std::iter::repeat_n(value, 32768));
    data.push(3);
    data
}

#[test]
fn font_sets_preserve_order_across_groups_and_match_sequential_decoding() {
    let root = std::env::temp_dir().join(format!(
        "font-files-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    let files: Vec<_> = (0..9)
        .map(|i| {
            let path = root.join(format!("{i}.bin"));
            fs::write(
                &path,
                if i == 5 {
                    b"OTTOraw".to_vec()
                } else {
                    sample(i)
                },
            )
            .unwrap();
            path
        })
        .collect();
    let mut reference = AssetBundle::new();
    for f in &files {
        reference.add_font_file(f).unwrap();
    }
    assert_ne!(reference.fonts[0].as_slice(), reference.fonts[1].as_slice());
    for n in 0..=files.len() {
        let got = AssetBundle::from_font_files(&files[..n]).unwrap();
        assert_eq!(got.fonts.len(), n);
        for (actual, expected) in got.fonts.iter().zip(&reference.fonts[..n]) {
            assert_eq!(actual.as_slice(), expected.as_slice());
        }
    }
    // A broken font cannot silently disappear or shift subsequent indices.
    let mut broken = sample(2);
    broken[4..8].copy_from_slice(b"bad!");
    fs::write(&files[2], broken).unwrap();
    let err = AssetBundle::from_font_files(&files)
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("2.bin"), "{err}");
    fs::remove_dir_all(root).unwrap();
}
