//! Check the two comparison reports against the same compiled tables as rpc.discover.
//! The default desktop and gateway enable Reliquary. Adapter registrations are dynamic.
mod pinned;

use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write,
    fs,
    path::Path,
};

const REVISION: &str = "a428f5344f777ccafe389c79d5b09384abef1437";
// SHA-256 of the compact JSON pair [sorted regular names, sorted native names].
const DIGEST: &str = "015317429c92abff1b2809aedbe51d08fd1367e7bf75fd53bd3a0fe14b757abc";
const BEGIN: &str = "<!-- gateway-inventory:begin -->";
const END: &str = "<!-- gateway-inventory:end -->";
type Names<'a> = BTreeSet<&'a str>;

fn unique<'a>(methods: impl IntoIterator<Item = &'a str>) -> Result<Names<'a>> {
    let mut names = Names::new();
    for method in methods {
        ensure!(names.insert(method), "duplicate gateway method {method}");
    }
    Ok(names)
}

fn verify_pin() -> Result<()> {
    let lists = [pinned::REGULAR, pinned::NATIVE];
    let bytes = serde_json::to_vec(&lists)?;
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let hex = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    ensure!(
        hex == DIGEST,
        "review the OpenRPC method names at {REVISION}"
    );
    if let Some(path) = env::var_os("MERCURY_OPENRPC") {
        let contract: serde_json::Value = serde_json::from_slice(&fs::read(path)?)?;
        for (key, expected) in ["methods", "x-canonical-methods"].into_iter().zip(lists) {
            let mut names: Vec<_> = contract[key]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("missing {key}"))?
                .iter()
                .map(|row| {
                    row["name"]
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("missing name in {key}"))
                })
                .collect::<Result<_>>()?;
            names.sort_unstable();
            ensure!(names == expected, "expected {key} from {REVISION}");
        }
    }
    Ok(())
}

fn display<'a>(names: impl Iterator<Item = &'a &'a str>) -> String {
    let joined = names
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "—".into()
    } else {
        joined
    }
}

fn reports<'a>(
    regular: &Names<'a>,
    native: &Names<'a>,
    mercury: &Names<'a>,
) -> [(&'static str, String); 2] {
    let stock = regular | native;
    let overlap = regular & native;
    let summary = format!(
        "Mercury declares **{}** static methods in the default build. **{}** match names in the pinned contract and **{}** fall outside its two lists.",
        mercury.len(),
        mercury.intersection(&stock).count(),
        mercury.difference(&stock).count()
    );
    let mut counts = format!(
        "{summary}\n\n| Stock list | Unique names | In Mercury's static tables | Absent |\n| --- | ---: | ---: | ---: |"
    );
    for (label, names) in [
        ("`methods`", regular),
        ("`x-canonical-methods`", native),
        ("In both", &overlap),
        ("Either list", &stock),
    ] {
        write!(
            counts,
            "\n| {label} | {} | {} | {} |",
            names.len(),
            names.intersection(mercury).count(),
            names.difference(mercury).count()
        )
        .unwrap();
    }
    let mut detail = format!(
        "The stock contract lists **{}** regular and **{}** canonical methods. **{}** appear in both lists, giving **{}** unique names. {summary}\n\n| Regular namespace | In Mercury's static tables | Absent |\n| --- | --- | --- |",
        regular.len(),
        native.len(),
        overlap.len(),
        stock.len()
    );
    let mut groups: BTreeMap<&str, Names> = BTreeMap::new();
    for &name in regular {
        let prefix = name.split_once('.').map_or(name, |(prefix, _)| prefix);
        groups.entry(prefix).or_default().insert(name);
    }
    for (prefix, group) in groups {
        write!(
            detail,
            "\n| {prefix} | {} | {} |",
            display(group.intersection(mercury)),
            display(group.difference(mercury))
        )
        .unwrap();
    }
    let native_only = native - regular;
    for (title, methods) in [
        ("Canonical-only names present", &native_only & mercury),
        ("Canonical-only names absent", &native_only - mercury),
        (
            "Mercury static names outside both stock lists",
            mercury - &stock,
        ),
    ] {
        write!(
            detail,
            "\n\n**{title} ({}).** {}.",
            methods.len(),
            display(methods.iter())
        )
        .unwrap();
    }
    [
        ("API_PARITY_REPORT.md", counts),
        ("FEATURE_PARITY.md", detail),
    ]
}

fn replace_block(text: &str, block: &str) -> Result<String> {
    ensure!(
        text.contains(&format!(
            "/blob/{REVISION}/apps/shared/src/gateway-contract.openrpc.json"
        )),
        "missing link to the pinned OpenRPC contract"
    );
    ensure!(
        text.matches(BEGIN).count() == 1 && text.matches(END).count() == 1,
        "expected one pair of gateway inventory markers"
    );
    let (before, tail) = text.split_once(BEGIN).unwrap();
    let (_, after) = tail
        .split_once(END)
        .ok_or_else(|| anyhow::anyhow!("reversed inventory markers"))?;
    let newline = if tail.starts_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let block = block.replace('\n', newline);
    Ok(format!(
        "{before}{BEGIN}{newline}{block}{newline}{END}{after}"
    ))
}

#[test]
fn reports_are_current() -> Result<()> {
    verify_pin()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let regular = unique(pinned::REGULAR.iter().copied())?;
    let native = unique(pinned::NATIVE.iter().copied())?;
    let mercury = unique(super::static_methods())?;
    let mut changes = Vec::new();
    for (name, section) in reports(&regular, &native, &mercury) {
        let current = fs::read_to_string(root.join(name))?;
        let updated = replace_block(&current, &section)?;
        if current != updated {
            changes.push((name, updated));
        }
    }
    ensure!(
        changes.is_empty() || env::var("MERCURY_UPDATE_GATEWAY_REPORTS").as_deref() == Ok("1"),
        "stale inventory in {}. See docs/development.md#refresh-the-gateway-inventory",
        changes
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (name, updated) in changes {
        fs::write(root.join(name), updated)?;
    }
    Ok(())
}

#[test]
fn overlap_counts_once_and_renames_change_the_detailed_report() {
    let regular = Names::from(["a.one", "a.both"]);
    let native = Names::from(["a.both", "b.two", "b.missing"]);
    let registered = Names::from(["a.both", "b.two", "extra"]);
    let [(_, counts), (_, detail)] = reports(&regular, &native, &registered);
    assert!(counts.contains("| `methods` | 2 | 1 | 1 |"));
    assert!(counts.contains("| `x-canonical-methods` | 3 | 2 | 1 |"));
    assert!(counts.contains("| In both | 1 | 1 | 0 |"));
    assert!(counts.contains("| Either list | 4 | 2 | 2 |"));
    assert!(detail.contains("| a | `a.both` | `a.one` |"));
    assert!(detail.contains("Canonical-only names present (1).** `b.two`"));
    assert!(detail.contains("Canonical-only names absent (1).** `b.missing`"));
    assert!(!detail.contains("| b |"));
    for name in ["a.both", "b.two", "b.missing", "extra"] {
        assert_eq!(detail.matches(&format!("`{name}`")).count(), 1);
    }
    let renamed = Names::from(["a.both", "b.two", "replacement"]);
    let [(_, new_counts), (_, new_detail)] = reports(&regular, &native, &renamed);
    assert_eq!(counts, new_counts);
    assert_ne!(detail, new_detail);
    assert!(unique(["a", "a"]).is_err());
}

#[test]
fn replacements_preserve_history_and_require_an_unambiguous_pin() {
    for eol in ["\n", "\r\n"] {
        let link = format!("/blob/{REVISION}/apps/shared/src/gateway-contract.openrpc.json");
        let old = [link.as_str(), BEGIN, "old", END, "old history"].join(eol);
        let new = replace_block(&old, "first\nsecond").unwrap();
        assert_eq!(new, old.replacen("old", &format!("first{eol}second"), 1));
        assert_eq!(new, replace_block(&new, "first\nsecond").unwrap());
        for invalid in [
            format!("{old}{END}"),
            old.replace(BEGIN, ""),
            old.replace(REVISION, "changed"),
            format!("{link}{END}{BEGIN}"),
        ] {
            assert!(replace_block(&invalid, "replacement").is_err());
        }
    }
}
