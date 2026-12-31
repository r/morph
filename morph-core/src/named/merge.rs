use super::*;

#[derive(Clone, Debug)]
pub struct Merge {
    entries: Vec<Entry>,
    conflicts: Vec<Conflict>,
}

#[derive(Clone, Debug)]
enum Conflict {
    Edit {
        name: String,
        kind: &'static str,
        versions: [Option<Hash>; 3],
    },
    Order([Vec<String>; 3]),
}

impl Merge {
    pub fn clean(&self) -> bool {
        self.conflicts.is_empty()
    }

    pub fn description(&self) -> String {
        if self.clean() {
            return format!(
                "Named prompts merge cleanly ({} instructions)",
                self.entries.len()
            );
        }
        let details: Vec<_> = self
            .conflicts
            .iter()
            .map(|c| match c {
                Conflict::Edit { name, kind, .. } => format!("{name} ({kind})"),
                Conflict::Order(_) => "instruction order".into(),
            })
            .collect();
        format!("Prompt conflicts in {}. Resolve with morph prompt write, then merge with --pipeline HASH", details.join(", "))
    }

    pub fn report(&self, store: &dyn Store) -> Result<Value> {
        let mut conflicts = vec![];
        for c in &self.conflicts {
            conflicts.push(match c {
                Conflict::Edit {
                    name,
                    kind,
                    versions,
                } => {
                    let get = |v: Option<Hash>| v.map(|h| text(store, h)).transpose();
                    json!({"kind":kind,"name":name,"base":get(versions[0])?,
                        "ours":get(versions[1])?, "theirs":get(versions[2])?})
                }
                Conflict::Order([base, ours, theirs]) => json!({
                    "kind":"order", "base":base,"ours":ours,"theirs":theirs
                }),
            });
        }
        let pipeline = if self.clean() {
            Some(store.hash_object(&MorphObject::Pipeline(pipeline(&self.entries)))?)
        } else {
            None
        };
        Ok(json!({
            "clean": self.clean(), "conflicts": conflicts, "pipeline":pipeline,
            "prompts":manifest(store,&self.entries)?,
        }))
    }

    pub(crate) fn pipeline(&self, store: &dyn Store) -> Result<Pipeline> {
        if !self.clean() {
            return Err(MorphError::Other(self.description()));
        }
        for e in &self.entries {
            if store.is_forgotten(&e.hash)? || !store.has(&e.hash)? {
                return Err(MorphError::Other(format!(
                    "prompt {} is unavailable",
                    e.name
                )));
            }
        }
        Ok(pipeline(&self.entries))
    }

    pub fn store(&self, store: &dyn Store) -> Result<Hash> {
        store.put(&MorphObject::Pipeline(self.pipeline(store)?))
    }
}

type Index<'a> = BTreeMap<&'a str, (usize, Hash)>;

fn index(entries: &[Entry]) -> Index<'_> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.name.as_str(), (i, e.hash)))
        .collect()
}

fn moved(name: &str, base: &Index, side: &Index) -> bool {
    let (Some((before, _)), Some((now, _))) = (base.get(name), side.get(name)) else {
        return false;
    };
    base.iter().any(|(other, (old, _))| {
        side.get(other)
            .is_some_and(|(new, _)| (before < old) != (now < new))
    })
}

/// A three-way decision for a pair's relative order. An inversion on either
/// side overrides unchanged base order. A new name has no base position, so
/// contradictory positions on both sides are a conflict.
fn precedes(
    a: &[Option<usize>; 3],
    b: &[Option<usize>; 3],
) -> std::result::Result<Option<bool>, ()> {
    let before = |i: usize| a[i].zip(b[i]).map(|(x, y)| x < y);
    let (base, ours, theirs) = (before(0), before(1), before(2));
    match (base, ours, theirs) {
        (_, Some(x), Some(y)) if x == y => Ok(Some(x)),
        (Some(original), Some(_), Some(_)) => Ok(Some(!original)),
        (None, Some(_), Some(_)) => Err(()),
        _ => Ok(ours.or(theirs).or(base)),
    }
}

/// Merge precedence constraints without storing a quadratic edge matrix.
/// Independent insertions at one gap use lexical name order on both hosts.
/// A cycle has no compatible linear order and needs an explicit decision.
fn order<'a>(
    sides: &[&[Entry]; 3],
    indexes: &[Index<'a>; 3],
    keep: &BTreeMap<&'a str, Hash>,
) -> Option<Vec<Entry>> {
    let filtered = sides.map(|side| {
        side.iter()
            .filter_map(|e| keep.get_key_value(e.name.as_str()).map(|(&name, _)| name))
            .collect::<Vec<_>>()
    });
    let as_entries = |names: &[&str]| {
        names
            .iter()
            .map(|&name| Entry {
                name: name.into(),
                hash: keep[name],
            })
            .collect()
    };
    if filtered[1] == filtered[2] || filtered[0] == filtered[2] {
        return Some(as_entries(&filtered[1]));
    }
    if filtered[0] == filtered[1] {
        return Some(as_entries(&filtered[2]));
    }
    let names: Vec<_> = keep.keys().copied().collect();
    let positions: Vec<_> = names
        .iter()
        .map(|name| indexes.each_ref().map(|side| side.get(name).map(|v| v.0)))
        .collect();
    let mut deps = vec![0usize; names.len()];
    for i in 0..names.len() {
        for j in 0..i {
            if let Some(i_first) = precedes(&positions[i], &positions[j]).ok()? {
                deps[if i_first { j } else { i }] += 1;
            }
        }
    }
    let mut ready: BTreeSet<usize> = (0..names.len()).filter(|&i| deps[i] == 0).collect();
    let mut out = vec![];
    while let Some(i) = ready.pop_first() {
        out.push(names[i]);
        for j in 0..names.len() {
            if deps[j] > 0 && precedes(&positions[i], &positions[j]) == Ok(Some(true)) {
                deps[j] -= 1;
                if deps[j] == 0 {
                    ready.insert(j);
                }
            }
        }
    }
    (out.len() == names.len()).then(|| as_entries(&out))
}

pub fn merge(base: &[Entry], ours: &[Entry], theirs: &[Entry]) -> Merge {
    let sides = [base, ours, theirs];
    let indexes = sides.map(index);
    let names: BTreeSet<_> = indexes.iter().flat_map(|i| i.keys().copied()).collect();
    let mut keep = BTreeMap::new();
    let mut conflicts = vec![];
    for name in names {
        let versions = indexes.each_ref().map(|side| side.get(name).map(|v| v.1));
        let [old, a, b] = versions;
        let removed_and_moved = old.is_some()
            && a.is_some() != b.is_some()
            && moved(name, &indexes[0], &indexes[if a.is_some() { 1 } else { 2 }]);
        let chosen = if a == b {
            a
        } else if a == old && !removed_and_moved {
            b
        } else if b == old && !removed_and_moved {
            a
        } else {
            let kind = if old.is_none() {
                "add/add"
            } else if a.is_none() || b.is_none() {
                "delete/edit"
            } else {
                "edit/edit"
            };
            conflicts.push(Conflict::Edit {
                name: name.into(),
                kind,
                versions,
            });
            continue;
        };
        if let Some(hash) = chosen {
            keep.insert(name, hash);
        }
    }
    let entries = order(&sides, &indexes, &keep).unwrap_or_else(|| {
        conflicts.push(Conflict::Order(
            sides.map(|s| s.iter().map(|e| e.name.clone()).collect()),
        ));
        vec![]
    });
    Merge { entries, conflicts }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(order: &str) -> Vec<Entry> {
        order
            .chars()
            .map(|s| Entry {
                name: s.to_string(),
                hash: Hash::from_bytes([s as u8; 32]),
            })
            .collect()
    }

    #[test]
    fn compatible_and_conflicting_orders_are_independent_of_branch_direction() {
        let base = source("abcd");
        let orders = [
            "abcd", "abdc", "adbc", "cbda", "acdb", "bcad", "cadb", "dcba", "xbcda", "abxcyd",
            "abcyxd", "abdcx", "xacyb", "axbc", "bca", "bcadxy", "xyz", "",
        ];
        for left in orders {
            let a = source(left);
            assert_eq!(merge(&base, &base, &a).entries, a);
            assert_eq!(merge(&base, &a, &a).entries, a);
            for right in orders {
                let b = source(right);
                let ab = merge(&base, &a, &b);
                let ba = merge(&base, &b, &a);
                assert_eq!(ab.clean(), ba.clean(), "{left} / {right}");
                assert_eq!(ab.entries, ba.entries, "{left} / {right}");
                if ab.clean() {
                    let names: BTreeSet<_> = ab.entries.iter().map(|e| e.name.as_str()).collect();
                    assert_eq!(names.len(), ab.entries.len());
                    for e in a.iter().chain(&b) {
                        let should_keep = !base.contains(e) || (a.contains(e) && b.contains(e));
                        assert_eq!(names.contains(e.name.as_str()), should_keep);
                    }
                    assert_eq!(
                        crate::named::entries(&pipeline(&ab.entries)).unwrap(),
                        Some(ab.entries)
                    );
                }
            }
        }
    }

    #[test]
    fn deleting_and_reordering_the_same_prompt_is_a_conflict() {
        assert!(!merge(&source("abc"), &source("ac"), &source("bac")).clean());
    }
}
