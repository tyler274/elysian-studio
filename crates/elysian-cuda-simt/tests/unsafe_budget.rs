//! The crate's whole unsafe surface is the one module loader in `simt.rs`.

use std::path::Path;

#[test]
fn exactly_one_unsafe_block_and_allow() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let (mut blocks, mut allows) = (0, 0);
    for entry in std::fs::read_dir(&src).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        blocks += text.matches("unsafe {").count();
        allows += text.matches("#[allow(unsafe_code)]").count();
    }
    assert_eq!((blocks, allows), (1, 1), "unsafe blocks, allows in {src:?}");
}
