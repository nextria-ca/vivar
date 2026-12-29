//! Solving conda match specs against a channel: newest first, one build per
//! package, going back from a conflict to the choices it came from. Virtual
//! packages describe the
//! machine; `constrains` entries bound packages that happen to be present.

use crate::condaspec::{MatchSpec, Record};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Where candidates come from: a channel, or a fixed set in tests.
pub trait Provider {
    /// Every record of `name`, newest first.
    fn candidates(&self, name: &str) -> Result<Vec<Record>>;
}

impl Provider for crate::condaindex::Channel {
    fn candidates(&self, name: &str) -> Result<Vec<Record>> {
        self.records(name)
    }
}

/// Several channels, first match wins (a name found in one is never looked
/// up in the next: channel priority, as conda's strict mode).
pub struct Channels<'a>(pub Vec<&'a dyn Provider>);

impl Provider for Channels<'_> {
    fn candidates(&self, name: &str) -> Result<Vec<Record>> {
        for c in &self.0 {
            let r = c.candidates(name)?;
            if !r.is_empty() {
                return Ok(r);
            }
        }
        Ok(Vec::new())
    }
}

#[derive(Clone)]
struct State {
    assigned: Vec<Record>,
    specs: BTreeMap<String, Vec<MatchSpec>>,
    pending: VecDeque<(String, MatchSpec)>,
}

struct Frame {
    name: String,
    candidates: Vec<Record>,
    next: usize,
    before: State,
    /// Packages the failures met below this choice came from: only another
    /// build of one of these can help.
    conflict: BTreeSet<String>,
}

pub struct Solver<'a> {
    provider: &'a dyn Provider,
    virtuals: Vec<Record>,
    /// What the current lock has: kept when still acceptable.
    prefer: BTreeMap<String, (String, String)>,
    upgrade_all: bool,
    cache: BTreeMap<String, Vec<Record>>,
    /// The first dead end met: the explanation when nothing else works out
    /// either (a missing virtual package, a name no channel has).
    first_dead_end: Option<String>,
    /// The project's own specs.
    roots: Vec<MatchSpec>,
}

impl<'a> Solver<'a> {
    pub fn new(provider: &'a dyn Provider, virtuals: Vec<Record>) -> Solver<'a> {
        Solver {
            provider,
            virtuals,
            prefer: BTreeMap::new(),
            upgrade_all: false,
            cache: BTreeMap::new(),
            first_dead_end: None,
            roots: Vec::new(),
        }
    }

    /// Versions and builds to keep (the current lock) unless `upgrade`.
    pub fn prefer(mut self, locked: BTreeMap<String, (String, String)>, upgrade: bool) -> Self {
        self.prefer = locked;
        self.upgrade_all = upgrade;
        self
    }

    fn all_candidates(&mut self, name: &str) -> Result<Vec<Record>> {
        if name.starts_with("__") {
            return Ok(self
                .virtuals
                .iter()
                .filter(|r| r.name == name)
                .cloned()
                .collect());
        }
        if let Some(c) = self.cache.get(name) {
            return Ok(c.clone());
        }
        let mut recs = self.provider.candidates(name)?;
        recs.sort_by_key(|r| std::cmp::Reverse(r.sort_key()));
        if !self.upgrade_all {
            if let Some((v, b)) = self.prefer.get(name) {
                if let Some(i) = recs.iter().position(|r| r.version == *v && r.build == *b) {
                    let r = recs.remove(i);
                    recs.insert(0, r);
                }
            }
        }
        self.cache.insert(name.to_owned(), recs.clone());
        Ok(recs)
    }

    /// The `constrains` entries of assigned packages that name `name`.
    fn constraints_on(state: &State, name: &str) -> Vec<MatchSpec> {
        let mut out = Vec::new();
        for r in &state.assigned {
            for c in &r.constrains {
                if let Ok(spec) = MatchSpec::parse(c) {
                    if spec.name == name {
                        out.push(spec);
                    }
                }
            }
        }
        out
    }

    /// Candidates of `name` acceptable to every spec and constraint in force.
    fn acceptable(&mut self, state: &State, name: &str) -> Result<Vec<Record>> {
        let specs = state.specs.get(name).cloned().unwrap_or_default();
        let constraints = Self::constraints_on(state, name);
        let all = self.all_candidates(name)?;
        Ok(all
            .into_iter()
            .filter(|r| specs.iter().all(|s| s.matches(r)))
            .filter(|r| constraints.iter().all(|c| c.matches(r)))
            // A record's own constrains must hold for what is already chosen.
            .filter(|r| {
                r.constrains.iter().all(|c| match MatchSpec::parse(c) {
                    Ok(spec) => state
                        .assigned
                        .iter()
                        .find(|a| a.name == spec.name)
                        .is_none_or(|a| spec.matches(a)),
                    Err(_) => true,
                })
            })
            .collect())
    }

    pub fn solve(mut self, roots: &[MatchSpec]) -> Result<Vec<Record>> {
        let mut state = State {
            assigned: Vec::new(),
            specs: BTreeMap::new(),
            pending: VecDeque::new(),
        };
        self.roots = roots.to_vec();
        for r in roots {
            state
                .specs
                .entry(r.name.clone())
                .or_default()
                .push(r.clone());
            state
                .pending
                .push_back(("the project".to_owned(), r.clone()));
        }
        let mut frames: Vec<Frame> = Vec::new();
        let mut steps = 0usize;
        loop {
            steps += 1;
            if steps > 200_000 {
                bail!("the native solve did not converge after {steps} steps; the specs may be contradictory");
            }
            let Some((from, spec)) = state.pending.pop_front() else {
                break;
            };
            if let Some(current) = state.assigned.iter().find(|r| r.name == spec.name) {
                if spec.matches(current) {
                    continue;
                }
                // The chosen build no longer fits: try the next one.
                // Whatever was chosen with this spec has a part in it.
                let mut conflict: BTreeSet<String> = state
                    .assigned
                    .iter()
                    .filter(|r| format!("{} {}", r.name, r.version) == from)
                    .map(|r| r.name.clone())
                    .collect();
                conflict.insert(spec.name.clone());
                state = self.backtrack(&mut frames, conflict, &spec.name, &from, &spec)?;
                continue;
            }
            let candidates = self.acceptable(&state, &spec.name)?;
            if candidates.is_empty() {
                // Another build of whatever asked may not need this (a
                // noarch package with per-platform builds); the first dead
                // end is what gets reported if nothing works out.
                let why = self.explain(&state, &spec.name, &from, &spec)?;
                if frames.is_empty() {
                    bail!("{why}");
                }
                self.first_dead_end.get_or_insert(why);
                let conflict = self.reasons(&state, &spec.name)?;
                state = self.backtrack(&mut frames, conflict, &spec.name, &from, &spec)?;
                continue;
            }
            let chosen = candidates[0].clone();
            frames.push(Frame {
                name: spec.name.clone(),
                candidates,
                next: 1,
                before: state.clone(),
                conflict: BTreeSet::new(),
            });
            self.assign(&mut state, chosen)?;
        }
        // Virtual packages are the machine's, not the environment's.
        Ok(state
            .assigned
            .into_iter()
            .filter(|r| !r.name.starts_with("__"))
            .collect())
    }

    fn assign(&mut self, state: &mut State, record: Record) -> Result<()> {
        for d in &record.depends {
            let spec = MatchSpec::parse(d)
                .with_context(|| format!("{} {}: dependency {d:?}", record.name, record.version))?;
            // In force at once, so nothing chosen meanwhile goes against it.
            state
                .specs
                .entry(spec.name.clone())
                .or_default()
                .push(spec.clone());
            state
                .pending
                .push_back((format!("{} {}", record.name, record.version), spec));
        }
        state.assigned.push(record);
        Ok(())
    }

    /// A few chosen packages that together leave `name` without a build: one
    /// that asks for it, and for every build that does not fit, one that
    /// rules it out. The project's own specs always hold, so what they ask
    /// for or rule out blames nobody.
    fn reasons(&mut self, state: &State, name: &str) -> Result<BTreeSet<String>> {
        let on_name = |specs: &[String]| -> Vec<MatchSpec> {
            specs
                .iter()
                .filter_map(|d| MatchSpec::parse(d).ok())
                .filter(|s| s.name == name)
                .collect()
        };
        let wants: Vec<(&Record, Vec<MatchSpec>, Vec<MatchSpec>)> = state
            .assigned
            .iter()
            .map(|r| (r, on_name(&r.depends), on_name(&r.constrains)))
            .collect();
        let roots: Vec<MatchSpec> = self
            .roots
            .iter()
            .filter(|s| s.name == name)
            .cloned()
            .collect();
        let mut out = BTreeSet::new();
        if roots.is_empty() {
            if let Some((r, ..)) = wants.iter().find(|(_, depends, _)| !depends.is_empty()) {
                out.insert(r.name.clone());
            }
        }
        for build in self.all_candidates(name)? {
            if !roots.iter().all(|s| s.matches(&build)) {
                continue;
            }
            let own: Vec<MatchSpec> = build
                .constrains
                .iter()
                .filter_map(|c| MatchSpec::parse(c).ok())
                .collect();
            let rules_out =
                |(r, depends, constrains): &&(&Record, Vec<MatchSpec>, Vec<MatchSpec>)| {
                    !depends.iter().chain(constrains).all(|s| s.matches(&build))
                        || own.iter().any(|s| s.name == r.name && !s.matches(r))
                };
            let mut against = wants.iter().filter(rules_out).map(|(r, ..)| &r.name);
            let first = against.next();
            if let Some(first) = first {
                if !out.contains(first) && !against.any(|n| out.contains(n)) {
                    out.insert(first.clone());
                }
            }
        }
        Ok(out)
    }

    /// Goes back to the latest choice that has a part in the conflict and
    /// takes its next build. Choices with no part in it are undone without
    /// trying their other builds, which would fail the same way.
    fn backtrack(
        &mut self,
        frames: &mut Vec<Frame>,
        mut conflict: BTreeSet<String>,
        culprit: &str,
        from: &str,
        spec: &MatchSpec,
    ) -> Result<State> {
        loop {
            let Some(frame) = frames.last_mut() else {
                if let Some(why) = self.first_dead_end.take() {
                    bail!("{why}");
                }
                bail!("no build of {culprit} satisfies every requirement; {from} needs `{spec}`");
            };
            if !conflict.contains(&frame.name) {
                frames.pop();
                continue;
            }
            frame.conflict.append(&mut conflict);
            conflict = frame.conflict.clone();
            if frame.next >= frame.candidates.len() {
                // None of its builds helps: blame passes to what asked for
                // it and what limited the builds it had to choose from.
                let (name, before) = (frame.name.clone(), frame.before.clone());
                frames.pop();
                conflict.extend(self.reasons(&before, &name)?);
                conflict.remove(&name);
                continue;
            }
            let record = frame.candidates[frame.next].clone();
            frame.next += 1;
            let mut state = frame.before.clone();
            let name = frame.name.clone();
            // Only candidates still acceptable to the specs known then.
            let specs = state.specs.get(&name).cloned().unwrap_or_default();
            if !specs.iter().all(|s| s.matches(&record)) {
                continue;
            }
            self.assign(&mut state, record)?;
            return Ok(state);
        }
    }

    /// Why nothing fits `name`: every spec on it, or that it does not exist.
    fn explain(
        &mut self,
        state: &State,
        name: &str,
        from: &str,
        spec: &MatchSpec,
    ) -> Result<String> {
        let all = self.all_candidates(name)?;
        if all.is_empty() {
            if name.starts_with("__") {
                let hint = match name {
                    "__cuda" => {
                        " (no NVIDIA driver found here; CONDA_OVERRIDE_CUDA=12.4 says otherwise)"
                    }
                    "__glibc" => " (CONDA_OVERRIDE_GLIBC=2.28 sets it for another machine)",
                    _ => "",
                };
                return Ok(format!(
                    "{from} needs `{spec}`, a virtual package this machine does not provide{hint}"
                ));
            }
            return Ok(format!(
                "{from} needs `{spec}`, but the channel has no package named {name}"
            ));
        }
        let mut wants: BTreeSet<String> = state
            .specs
            .get(name)
            .map(|s| s.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        wants.insert(spec.to_string());
        let newest = all.first().map(|r| r.version.clone()).unwrap_or_default();
        Ok(format!(
            "no build of {name} satisfies {} (newest available: {newest}); {from} needs `{spec}`",
            wants.into_iter().collect::<Vec<_>>().join(" and ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::condaindex::virtual_record;

    struct Fixed(Vec<Record>);

    impl Provider for Fixed {
        fn candidates(&self, name: &str) -> Result<Vec<Record>> {
            Ok(self.0.iter().filter(|r| r.name == name).cloned().collect())
        }
    }

    fn rec(name: &str, version: &str, build: &str, number: u64, depends: &[&str]) -> Record {
        let mut r = virtual_record(name, version, build, "linux-64");
        r.build_number = number;
        r.depends = depends.iter().map(|d| d.to_string()).collect();
        r.filename = format!("{name}-{version}-{build}.conda");
        r
    }

    fn solve(provider: &Fixed, roots: &[&str]) -> Result<Vec<String>> {
        let virtuals = vec![virtual_record("__glibc", "2.35", "0", "linux-64")];
        let roots: Vec<MatchSpec> = roots.iter().map(|r| MatchSpec::parse(r).unwrap()).collect();
        let mut out: Vec<String> = Solver::new(provider, virtuals)
            .solve(&roots)?
            .iter()
            .map(|r| format!("{}={}={}", r.name, r.version, r.build))
            .collect();
        out.sort();
        Ok(out)
    }

    #[test]
    fn picks_newest_builds_and_backtracks() {
        let provider = Fixed(vec![
            rec(
                "python",
                "3.12.7",
                "h1_0",
                0,
                &["libz >=1.3", "__glibc >=2.17"],
            ),
            rec(
                "python",
                "3.13.0",
                "h1_0",
                0,
                &["libz >=1.3", "__glibc >=2.17"],
            ),
            rec(
                "python",
                "3.13.0",
                "h1_1",
                1,
                &["libz >=1.3", "__glibc >=2.17"],
            ),
            rec("libz", "1.3.1", "h0_0", 0, &[]),
            rec("libz", "1.2.13", "h0_0", 0, &[]),
            rec(
                "numpy",
                "2.1.0",
                "py313_0",
                0,
                &["python 3.13.*", "libz <1.3"],
            ),
            rec(
                "numpy",
                "2.0.0",
                "py313_0",
                0,
                &["python 3.13.*", "libz >=1.3"],
            ),
            rec(
                "numpy",
                "2.0.0",
                "py312_0",
                0,
                &["python 3.12.*", "libz >=1.3"],
            ),
            rec("old", "1.0", "0", 0, &["python 3.12.*"]),
            rec("needs-cuda", "1.0", "0", 0, &["__cuda >=12"]),
            // Per-platform builds of one noarch package: the newest wants
            // Windows, the next fits here.
            rec("ca-certificates", "2026.10", "h4c7d964_0", 1, &["__win"]),
            rec("ca-certificates", "2026.10", "hbd8a1cb_0", 0, &["__unix"]),
            rec("certs-user", "1.0", "0", 0, &["ca-certificates"]),
        ]);
        // Newest python, highest build number; numpy 2.1 wants an old libz
        // that python refuses, so numpy steps back to 2.0.
        assert_eq!(
            solve(&provider, &["numpy"]).unwrap(),
            vec![
                "libz=1.3.1=h0_0",
                "numpy=2.0.0=py313_0",
                "python=3.13.0=h1_1"
            ]
        );
        // A later spec on python forces the earlier choice back.
        assert_eq!(
            solve(&provider, &["numpy", "old"]).unwrap(),
            vec![
                "libz=1.3.1=h0_0",
                "numpy=2.0.0=py312_0",
                "old=1.0=0",
                "python=3.12.7=h1_0"
            ]
        );
        let virtuals = vec![virtual_record("__unix", "0", "0", "linux-64")];
        let roots = vec![MatchSpec::parse("certs-user").unwrap()];
        let certs: Vec<String> = Solver::new(&provider, virtuals)
            .solve(&roots)
            .unwrap()
            .iter()
            .map(|r| format!("{}={}", r.name, r.build))
            .collect();
        assert!(
            certs.contains(&"ca-certificates=hbd8a1cb_0".to_owned()),
            "{certs:?}"
        );
        let err = solve(&provider, &["needs-cuda"]).unwrap_err().to_string();
        assert!(
            err.contains("__cuda") && err.contains("virtual package"),
            "{err}"
        );
        let err = solve(&provider, &["nothing"]).unwrap_err().to_string();
        assert!(err.contains("no package named nothing"), "{err}");
        let err = solve(&provider, &["python >=4"]).unwrap_err().to_string();
        assert!(err.contains("newest available: 3.13.0"), "{err}");
    }

    #[test]
    fn a_conflict_is_not_retried_with_every_build_of_unrelated_packages() {
        let mut recs = vec![
            rec("top", "2", "0", 0, &["shared >=2"]),
            rec("top", "1", "0", 0, &["shared 1.*"]),
            rec("last", "1", "0", 0, &["shared 1.*"]),
            rec("shared", "1.5", "0", 0, &[]),
            rec("shared", "2.5", "0", 0, &[]),
        ];
        let mut roots = vec!["top".to_owned()];
        for i in 0..14 {
            for v in ["1", "2", "3", "4"] {
                recs.push(rec(&format!("filler{i}"), v, "0", 0, &[]));
            }
            roots.push(format!("filler{i}"));
        }
        roots.push("last".to_owned());
        let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
        let got = solve(&Fixed(recs), &roots).unwrap();
        assert!(got.contains(&"top=1=0".to_owned()), "{got:?}");
        assert!(got.contains(&"shared=1.5=0".to_owned()), "{got:?}");
        // What had no part in it keeps its newest build.
        assert!(got.contains(&"filler13=4=0".to_owned()), "{got:?}");
    }

    #[test]
    fn constrains_bound_what_is_present_and_the_lock_is_preferred() {
        let mut mkl = rec("libblas", "3.9.0", "mkl", 0, &[]);
        mkl.constrains = vec!["liblapack 3.9.0 mkl".into()];
        let provider = Fixed(vec![
            rec("libblas", "3.9.0", "netlib", 1, &[]),
            mkl,
            rec("liblapack", "3.9.0", "netlib", 0, &["libblas 3.9.0 netlib"]),
            rec("liblapack", "3.9.0", "mkl", 0, &["libblas 3.9.0 mkl"]),
            rec("app", "1.0", "0", 0, &["liblapack", "libblas"]),
        ]);
        let out = solve(&provider, &["app"]).unwrap();
        assert!(
            out.contains(&"libblas=3.9.0=netlib".to_owned())
                && out.contains(&"liblapack=3.9.0=netlib".to_owned()),
            "{out:?}"
        );
        // With the mkl pair locked, the solve keeps it.
        let roots = vec![MatchSpec::parse("app").unwrap()];
        let locked = BTreeMap::from([
            ("libblas".to_owned(), ("3.9.0".to_owned(), "mkl".to_owned())),
            (
                "liblapack".to_owned(),
                ("3.9.0".to_owned(), "mkl".to_owned()),
            ),
        ]);
        let kept: Vec<String> = Solver::new(&provider, vec![])
            .prefer(locked, false)
            .solve(&roots)
            .unwrap()
            .iter()
            .map(|r| format!("{}={}", r.name, r.build))
            .collect();
        assert!(
            kept.contains(&"libblas=mkl".to_owned()) && kept.contains(&"liblapack=mkl".to_owned()),
            "{kept:?}"
        );
    }
}
