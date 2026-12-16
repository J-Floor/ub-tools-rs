//! The source walk in Python-parity mode matches the Python crapper: no Swift/Vue skips,
//! test directories judged on the path below the root's parent, symlinked files included.

use std::fs;
use std::path::{Path, PathBuf};

use crapper_lib::discover::{iter_source_files, language_of};
use crapper_lib::languages::typescript::set_python_parity;

fn touch(root: &Path, relative: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "export const a = 1;\n").unwrap();
}

fn names(root: &Path, files: Vec<PathBuf>) -> Vec<String> {
    let canonical = fs::canonicalize(root).unwrap();
    files
        .iter()
        .map(|file| {
            file.strip_prefix(&canonical)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn python_parity_walk() {
    let dir = std::env::temp_dir().join(format!("crapper-parity-walk-{}", std::process::id()));
    let root = dir.join("tests").join("pkg");
    let _ = fs::remove_dir_all(&dir);
    for file in [
        "src/a.ts",
        "src/.build/b.ts",
        "src/DerivedData/c.ts",
        "src/c.test.ts",
        "src/tests/d.ts",
        "src/Card.vue",
        "src/Box.swift",
        "src/e.js",
    ] {
        touch(&root, file);
    }
    std::os::unix::fs::symlink(root.join("src/a.ts"), root.join("src/link.ts")).unwrap();

    set_python_parity(true);
    assert_eq!(language_of("Card.vue"), None);
    assert_eq!(language_of("Box.swift"), None);
    let found = names(&root, iter_source_files(&[root.join("src")]));
    set_python_parity(false);
    // The symlink resolves to a.ts, so it appears once; `.build` and `DerivedData` are walked;
    // the `tests` directory above the package does not hide anything.
    let mut expected: Vec<String> = [
        "src/.build/b.ts",
        "src/DerivedData/c.ts",
        "src/a.ts",
        "src/e.js",
    ]
    .iter()
    .map(|file| (*file).to_string())
    .collect();
    expected.sort();
    let mut found = found;
    found.sort();
    assert_eq!(found, expected);
    let _ = fs::remove_dir_all(&dir);
}
