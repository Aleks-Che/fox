// What of the workspace's `Cargo.lock` decides the shader translator's output: the packages the
// translator is built from, by name, version and checksum. Used by `build.rs` (included there) for
// the translator's fingerprint, and tested with the crate's tests.

/// One `[[package]]` of a `Cargo.lock`: name, version, checksum (empty for a path package), and its
/// dependencies as written (`name` or `name version` or `name version (source)`).
struct Package<'a> {
    name: &'a str,
    version: &'a str,
    checksum: &'a str,
    deps: Vec<&'a str>,
}

fn packages(lock: &str) -> Vec<Package<'_>> {
    let mut out = Vec::new();
    for block in lock.split("[[package]]").skip(1) {
        let value = |key: &str| {
            block
                .lines()
                .find_map(|l| {
                    l.trim()
                        .strip_prefix(key)?
                        .trim_start()
                        .strip_prefix('=')
                        .map(|v| v.trim().trim_matches('"'))
                })
                .unwrap_or("")
        };
        let mut deps = Vec::new();
        if let Some(at) = block.find("dependencies = [") {
            let rest = &block[at + "dependencies = [".len()..];
            let end = rest.find(']').unwrap_or(rest.len());
            deps.extend(
                rest[..end]
                    .split(',')
                    .map(|d| d.trim().trim_matches('"'))
                    .filter(|d| !d.is_empty()),
            );
        }
        out.push(Package {
            name: value("name"),
            version: value("version"),
            checksum: value("checksum"),
            deps,
        });
    }
    out
}

/// The packages `root` is built from (itself and everything it depends on, however deep), one line
/// each, `name version checksum`, sorted: what of the lock file decides that crate's code. A package
/// nothing of `root` depends on, added, removed or changed, leaves it as it is.
#[allow(dead_code)]
pub(crate) fn built_from(lock: &str, root: &str) -> String {
    let all = packages(lock);
    let find = |dep: &str| {
        let mut words = dep.split_whitespace();
        let name = words.next().unwrap_or("");
        let version = words.next();
        all.iter()
            .position(|p| p.name == name && version.is_none_or(|v| p.version == v))
    };
    let mut seen = vec![false; all.len()];
    let mut todo: Vec<usize> = find(root).into_iter().collect();
    while let Some(i) = todo.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        todo.extend(all[i].deps.iter().filter_map(|d| find(d)));
    }
    let mut lines: Vec<String> = all
        .iter()
        .zip(&seen)
        .filter(|(_, s)| **s)
        .map(|(p, _)| format!("{} {} {}", p.name, p.version, p.checksum))
        .collect();
    lines.sort();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_packages_do_not_change_the_translator_lock_slice() {
        let base = r#"
[[package]]
name = "victory-shader"
version = "0.1.0"
dependencies = [
 "blake3",
]

[[package]]
name = "blake3"
version = "1.5.0"
checksum = "aaaa"

[[package]]
name = "unrelated"
version = "0.2.0"
checksum = "bbbb"
"#;
        let changed = base.replace("checksum = \"bbbb\"", "checksum = \"cccc\"");
        assert_eq!(
            built_from(base, "victory-shader"),
            built_from(&changed, "victory-shader")
        );
        let bumped = base.replace("checksum = \"aaaa\"", "checksum = \"dddd\"");
        assert_ne!(
            built_from(base, "victory-shader"),
            built_from(&bumped, "victory-shader")
        );
    }
}
