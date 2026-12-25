//! Who gets what when plugins want the same thing. A claim names one thing that
//! only one plugin can control, such as frame pacing or a key. Load order never
//! matters. Either one claimant supports all others and leads, or the user picks.
//!
//! Support is declared by the plugin that wants to work with another one. The
//! supported plugin needs no change and is not told.
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize, de::Error};
use std::collections::BTreeMap;

/// Plugin IDs its author has tested it with, and in which versions. Written as
/// `{"core.vrr": ">=1.9, <2"}`, or `"*"` for any.
pub(crate) type Supports = BTreeMap<String, VersionReq>;

pub(super) fn versions<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Supports, D::Error> {
    BTreeMap::<String, String>::deserialize(d)?
        .into_iter()
        .map(|(id, req)| Ok((id, VersionReq::parse(&req).map_err(D::Error::custom)?)))
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct Claimant<'a> {
    pub id: &'a str,
    pub version: Option<&'a str>,
    pub supports: &'a Supports,
    /// The application's registered default or, absent that, the plain package binding.
    pub incumbent: bool,
}

/// A plugin and the ones it was handed to call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lead {
    pub id: String,
    pub next: Vec<Lead>,
}
impl Lead {
    /// Front first.
    pub fn ids(&self) -> Vec<&str> {
        std::iter::once(self.id.as_str())
            .chain(self.next.iter().flat_map(Self::ids))
            .collect()
    }

    /// Who takes over when the one before does not handle something. A plugin
    /// with several behind it has to decide between them itself.
    pub fn chain(&self) -> Vec<String> {
        let mut lead = self;
        let mut out = vec![lead.id.clone()];
        while let [next] = lead.next.as_slice() {
            out.push(next.id.clone());
            lead = next;
        }
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Settled {
    pub lead: Option<Lead>,
    /// Nobody supports all others and the user has not picked. Only the
    /// incumbent runs meanwhile, if there is one.
    pub clash: bool,
}

/// One question for the user, or one they have answered.
#[derive(Serialize)]
pub(crate) struct Choice {
    pub claim: String,
    pub title: String,
    pub options: Vec<Choices>,
    /// What runs now, front first.
    pub active: Vec<String>,
    pub needed: bool,
}
#[derive(Serialize)]
pub(crate) struct Choices {
    pub id: String,
    /// What would run after picking this one, front first.
    pub runs: Vec<String>,
}

struct Graph<'a> {
    of: Vec<Claimant<'a>>,
    /// edge[i][j]: i supports j in its installed version.
    edge: Vec<Vec<bool>>,
}

impl<'a> Graph<'a> {
    fn new(claimants: &[Claimant<'a>]) -> Self {
        let mut of = claimants.to_vec();
        of.sort_by_key(|c| c.id);
        let tested = |req: &VersionReq, version: Option<&str>| match version
            .and_then(|v| Version::parse(v).ok())
        {
            Some(v) => req.matches(&v),
            None => *req == VersionReq::STAR,
        };
        let edge = of
            .iter()
            .map(|i| {
                of.iter()
                    .map(|j| {
                        i.id != j.id
                            && i.supports
                                .get(j.id)
                                .is_some_and(|req| tested(req, j.version))
                    })
                    .collect()
            })
            .collect();
        Self { of, edge }
    }

    /// Plugins can support each other in a circle. Putting one in front opens it.
    fn put_in_front(&mut self, p: usize) {
        let behind = Self::reach(&self.edge, p);
        for i in (0..self.of.len()).filter(|i| behind[*i]) {
            self.edge[i][p] = false;
        }
    }

    fn reach(edge: &[Vec<bool>], from: usize) -> Vec<bool> {
        let mut seen = vec![false; edge.len()];
        let mut todo = vec![from];
        while let Some(i) = todo.pop() {
            for (j, _) in edge[i].iter().enumerate().filter(|(_, e)| **e) {
                if !seen[j] {
                    seen[j] = true;
                    todo.push(j);
                }
            }
        }
        seen
    }

    /// Everyone in `members` behind `front`, each called by exactly one other.
    fn tree(&self, front: usize, members: &[bool]) -> Option<Lead> {
        let n = self.of.len();
        let mut edge = self.edge.clone();
        for i in 0..n {
            for j in 0..n {
                edge[i][j] &= members[i] && members[j] && j != front;
            }
        }
        // Plugins that support each other further back leave it to their caller.
        let all: Vec<_> = (0..n).map(|i| Self::reach(&edge, i)).collect();
        for i in 0..n {
            for j in 0..n {
                edge[i][j] &= !all[j][i];
            }
        }
        let reach: Vec<_> = (0..n).map(|i| Self::reach(&edge, i)).collect();
        // Skip what a plugin further back already calls.
        let calls = |i: usize, j: usize| edge[i][j] && !(0..n).any(|k| edge[i][k] && reach[k][j]);
        for j in (0..n).filter(|j| members[*j] && *j != front) {
            if !reach[front][j] || (0..n).filter(|i| calls(*i, j)).count() != 1 {
                return None;
            }
        }
        fn build(g: &Graph<'_>, i: usize, calls: &impl Fn(usize, usize) -> bool) -> Lead {
            Lead {
                id: g.of[i].id.into(),
                next: (0..g.of.len())
                    .filter(|j| calls(i, *j))
                    .map(|j| build(g, j, calls))
                    .collect(),
            }
        }
        Some(build(self, front, &calls))
    }

    fn only_lead(&self, members: &[bool]) -> Option<Lead> {
        let mut found = (0..self.of.len())
            .filter(|i| members[*i])
            .filter_map(|i| self.tree(i, members));
        let lead = found.next()?;
        found.next().is_none().then_some(lead)
    }
}

/// The user's pick counts only where declarations leave a question open. A later
/// plugin that supports the picked one still goes in front of it.
pub(crate) fn settle(claimants: &[Claimant<'_>], pick: Option<&str>) -> Settled {
    let mut g = Graph::new(claimants);
    if let Some(lead) = g.only_lead(&vec![true; g.of.len()]) {
        return Settled {
            lead: Some(lead),
            clash: false,
        };
    }
    if let Some(p) = pick.and_then(|id| g.of.iter().position(|c| c.id == id)) {
        g.put_in_front(p);
        let behind = Graph::reach(&g.edge, p);
        let related: Vec<_> = (0..g.of.len())
            .map(|i| i == p || behind[i] || Graph::reach(&g.edge, i)[p])
            .collect();
        if let Some(lead) = g.only_lead(&related) {
            return Settled {
                lead: Some(lead),
                clash: false,
            };
        }
    }
    Settled {
        lead: g.of.iter().find(|c| c.incumbent).map(|c| Lead {
            id: c.id.into(),
            next: vec![],
        }),
        clash: !g.of.is_empty(),
    }
}

/// None if the plugins settled it among themselves.
pub(crate) fn choice(
    claim: &str,
    claimants: &[Claimant<'_>],
    pick: Option<&str>,
) -> Option<Choice> {
    if !settle(claimants, None).clash {
        return None;
    }
    let runs = |s: Settled| {
        s.lead
            .map(|l| l.ids().into_iter().map(String::from).collect())
            .unwrap_or_default()
    };
    let mut options: Vec<_> = claimants
        .iter()
        .filter_map(|c| {
            let s = settle(claimants, Some(c.id));
            (!s.clash).then(|| Choices {
                id: c.id.into(),
                runs: runs(s),
            })
        })
        .collect();
    options.sort_by(|a, b| a.id.cmp(&b.id));
    let now = settle(claimants, pick);
    Some(Choice {
        claim: claim.into(),
        title: super::packaged::title(claim),
        options,
        needed: now.clash,
        active: runs(now),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "B>A" reads B supports A.
    fn each_order(ids: &str, supports: &[&str], pick: Option<&str>, incumbent: &str) -> Settled {
        let mut declared: BTreeMap<&str, Supports> = BTreeMap::new();
        for s in supports {
            let (by, of) = s.split_once('>').unwrap();
            declared
                .entry(by)
                .or_default()
                .insert(of.into(), VersionReq::STAR);
        }
        let none = Supports::new();
        let list: Vec<_> = ids
            .split(' ')
            .filter(|i| !i.is_empty())
            .map(|id| Claimant {
                id,
                version: Some("1.0.0"),
                supports: declared.get(id).unwrap_or(&none),
                incumbent: id == incumbent,
            })
            .collect();
        fn permute<'a>(
            rest: Vec<Claimant<'a>>,
            done: Vec<Claimant<'a>>,
            f: &mut impl FnMut(&[Claimant<'a>]),
        ) {
            if rest.is_empty() {
                return f(&done);
            }
            for i in 0..rest.len() {
                let (mut rest, mut done) = (rest.clone(), done.clone());
                done.push(rest.remove(i));
                permute(rest, done, f);
            }
        }
        let first = settle(&list, pick);
        permute(list, vec![], &mut |order| {
            assert_eq!(settle(order, pick), first, "load order changed the result")
        });
        first
    }
    fn show(s: &Settled) -> String {
        fn walk(l: &Lead) -> String {
            match l.next.len() {
                0 => l.id.clone(),
                1 => format!("{}>{}", l.id, walk(&l.next[0])),
                _ => format!(
                    "{}>({})",
                    l.id,
                    l.next.iter().map(walk).collect::<Vec<_>>().join(" ")
                ),
            }
        }
        format!(
            "{}{}",
            s.lead.as_ref().map(walk).unwrap_or_default(),
            if s.clash { "?" } else { "" }
        )
    }

    #[test]
    fn declared_support_settles_a_claim_in_any_load_order() {
        for (ids, supports, pick, incumbent, want) in [
            ("", &[][..], None, "", ""),
            ("a", &[], None, "", "a"),
            // Newcomer supports the existing plugin.
            ("a b", &["b>a"], None, "a", "b>a"),
            ("a b c", &["c>b", "b>a"], None, "", "c>b>a"),
            // Knowing the whole chain does not skip the middle one.
            ("a b c", &["c>b", "b>a", "c>a"], None, "", "c>b>a"),
            // A bridge for two plugins that do not know each other.
            ("a b x", &["x>a", "x>b"], None, "", "x>(a b)"),
            ("a b x", &["x>a", "x>b", "a>b", "b>a"], None, "", "x>(a b)"),
            // Nobody supports all others. The incumbent stays until a pick.
            ("a b", &[], None, "", "?"),
            ("a b", &[], None, "a", "a?"),
            ("a b", &[], Some("b"), "a", "b"),
            ("a b c", &["b>a", "c>a"], None, "a", "a?"),
            ("a b c", &["b>a", "c>a"], Some("c"), "a", "c>a"),
            // Mutual support needs one answer, longer circles too.
            ("a b", &["a>b", "b>a"], None, "", "?"),
            ("a b", &["a>b", "b>a"], Some("a"), "", "a>b"),
            ("a b c", &["a>b", "b>c", "c>a"], None, "", "?"),
            ("a b c", &["a>b", "b>c", "c>a"], Some("b"), "", "b>c>a"),
            // A pick between two does not lock out a later plugin for one.
            ("a b d", &["d>a"], Some("a"), "", "d>a"),
            ("a b d", &["d>a"], Some("b"), "", "b"),
            // Or outlive the question it answered.
            ("a b", &["b>a"], Some("a"), "", "b>a"),
            ("a b", &[], Some("gone"), "a", "a?"),
            // Picking one that two others compete for leaves that open.
            ("a d e", &["d>a", "e>a"], Some("a"), "a", "a?"),
            // Nobody can be called by two plugins at once.
            ("a b c d", &["b>a", "c>a", "d>b", "d>c"], None, "a", "a?"),
        ] {
            assert_eq!(
                show(&each_order(ids, supports, pick, incumbent)),
                want,
                "{ids} {supports:?} pick {pick:?}"
            );
        }
    }

    #[test]
    fn support_ends_at_the_tested_versions() {
        let of = |req: &str| Supports::from([("a".to_string(), VersionReq::parse(req).unwrap())]);
        let none = Supports::new();
        let run = |req: &str, version: Option<&str>| {
            let supports = of(req);
            show(&settle(
                &[
                    Claimant {
                        id: "a",
                        version,
                        supports: &none,
                        incumbent: true,
                    },
                    Claimant {
                        id: "b",
                        version: None,
                        supports: &supports,
                        incumbent: false,
                    },
                ],
                None,
            ))
        };
        assert_eq!(run(">=1.9, <2", Some("1.9.2")), "b>a");
        assert_eq!(run(">=1.9, <2", Some("2.0.0")), "a?");
        // An unknown version was not tested, unless the author said any will do.
        assert_eq!(run(">=1.9, <2", None), "a?");
        assert_eq!(run("*", None), "b>a");
    }

    #[test]
    fn a_choice_shows_what_each_answer_would_run() {
        let a = Supports::from([("a".to_string(), VersionReq::STAR)]);
        let none = Supports::new();
        let c = |id, supports| Claimant {
            id,
            version: Some("1.0.0"),
            supports,
            incumbent: id == "a",
        };
        assert!(choice("x", &[c("a", &none), c("b", &a)], None).is_none());
        let all = [c("c", &a), c("a", &none), c("b", &a)];
        let open = choice("x", &all, None).unwrap();
        assert!(open.needed && open.active == ["a"]);
        // "a" alone would leave b and c competing for it.
        let options: Vec<_> = open.options.iter().map(|o| o.runs.join(">")).collect();
        assert_eq!(options, ["b>a", "c>a"]);
        let done = choice("x", &all, Some("c")).unwrap();
        assert!(!done.needed && done.active == ["c", "a"]);
    }
}
