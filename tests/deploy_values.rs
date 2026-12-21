use std::{fs, path::Path, process::Command};

#[test]
fn files_have_no_values_of_one_deployment() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let forbidden = [concat!("bas", "tone"), concat!("hey", "citizen")];
    let tracked = Command::new("git")
        .args(["ls-files", "-z", "--", "."])
        .current_dir(root)
        .output();

    if let Ok(output) = tracked
        && output.status.success()
    {
        let paths = String::from_utf8(output.stdout).expect("Git paths must use UTF-8.");
        for path in paths.split_terminator('\0') {
            check_file(root, &root.join(path), &forbidden);
        }
    } else {
        check_folder(root, root, &forbidden);
    }
}

fn check_folder(root: &Path, folder: &Path, forbidden: &[&str]) {
    for entry in fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        if matches!(
            entry.file_name().to_str(),
            Some("target" | ".git" | "deploy.env")
        ) {
            continue;
        }
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            check_folder(root, &entry.path(), forbidden);
        } else if kind.is_file() {
            check_file(root, &entry.path(), forbidden);
        }
    }
}

fn check_file(root: &Path, path: &Path, forbidden: &[&str]) {
    let name = path.strip_prefix(root).unwrap().display();
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("Cannot read {name}. {error}"));
    for word in forbidden {
        assert!(
            !bytes
                .windows(word.len())
                .any(|part| part.eq_ignore_ascii_case(word.as_bytes())),
            "ADR 0160 R-COVREPO-3: {name} contains a value of one deployment. Move it to deploy.env, which Git ignores."
        );
    }
}
