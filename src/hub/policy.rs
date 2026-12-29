use super::*;
use crate::slots::{
    max_from_status_slots, reserve_kind, room_from_status_slots, SlotNeed, SlotRoom,
};

// ------------------------------------------------------------- pure logic

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Avail {
    Free,
    /// Running or holding a coding (non-proof) task: usable for a proof lane
    /// only when no worker is free.
    CodingBusy,
    /// Running or holding a proof lane: takes nothing new.
    ProofBusy,
    /// Down, unreachable, locked, outside its window, host gated, auth failing.
    Blocked(String),
}

/// Why a worker takes no lane of one platform (#306).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneGap {
    /// `[[worker]] proof = false`: a coding-only worker (#466).
    ProofOff,
    /// The hub's `[[worker]] capabilities` leaves the platform out.
    NotConfigured,
    /// The worker's own `/status` says `capabilities.<lane> = false`.
    NotReported,
    /// Its `[[repo]]` does not watch the lane label there. The text is the
    /// one [`watch_gap`] gives.
    Unwatched(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerView {
    pub avail: Avail,
    /// Running tasks plus hub lanes not yet finished. Lower is preferred.
    pub load: usize,
    pub ios: bool,
    pub android: bool,
    /// Why `ios` / `android` is false, in the order of
    /// [`crate::hub_config::LANES`]. `None` for a platform the worker can
    /// take, and for a worker that is out altogether (`avail` says why).
    pub lane_gap: [Option<LaneGap>; 2],
    /// Free task-type slots. Unset caps stay unlimited.
    pub slots: SlotRoom,
    /// The worker's task caps (`host.slots` `max`), for the numbers in a
    /// wait reason. `u32::MAX` means that cap is unset.
    pub slot_max: SlotRoom,
    /// Live compute from `/status` (`None` = not reported; not projected).
    pub compute: Option<super::placement::Compute>,
    /// Hub lanes on this worker that have not started yet.
    pub pending: super::placement::Pending,
    /// Placement rank (higher = more room). `0` when not projected.
    pub headroom: i64,
    /// Room for two lanes of the task at once (proof on one host).
    pub fits_two: bool,
    /// The limit two lanes at once would go over, when `fits_two` is false.
    pub two_why: String,
    /// `[[worker]] preferred_capabilities` (#663), in the order of
    /// [`crate::hub_config::LANES`]. A soft rank only: it never makes a
    /// worker take or refuse a lane.
    pub prefers: [bool; 2],
}

impl Default for WorkerView {
    fn default() -> Self {
        Self {
            avail: Avail::Free,
            load: 0,
            ios: true,
            android: true,
            lane_gap: [None, None],
            slots: SlotRoom::unlimited(),
            slot_max: SlotRoom::unlimited(),
            compute: None,
            pending: super::placement::Pending::default(),
            headroom: 0,
            fits_two: true,
            two_why: String::new(),
            prefers: [false, false],
        }
    }
}

impl WorkerView {
    pub(super) fn can(&self, lane: Option<&str>) -> bool {
        match lane {
            Some("ios") => self.ios,
            Some("android") => self.android,
            _ => true,
        }
    }

    /// The worker prefers this platform lane (#663). `None` and non-platform
    /// lanes (coding, review) are never preferred.
    pub(super) fn prefers(&self, lane: Option<&str>) -> bool {
        match lane {
            Some("ios") => self.prefers[0],
            Some("android") => self.prefers[1],
            _ => false,
        }
    }

    /// Take the worker out of the lanes of platform `i` (an index into
    /// [`crate::hub_config::LANES`]). The first reason given is kept: a
    /// worker without the platform is not also said to miss its label.
    pub(super) fn close_lane(&mut self, i: usize, why: LaneGap) {
        match i {
            0 => self.ios = false,
            _ => self.android = false,
        }
        if let Some(slot) = self.lane_gap.get_mut(i) {
            slot.get_or_insert(why);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// `None` = the whole issue (coding).
    pub lane: Option<&'static str>,
    /// Index into the worker views.
    pub worker: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Nothing can take it right now; the intake label stays.
    Wait,
    Assign(Vec<Pick>),
}

/// One proof-lane task key: issue, `ios`/`android`, and retry round (1 = no `-rN`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofLaneKey {
    pub issue: i64,
    pub lane: &'static str,
    pub round: u32,
}

/// `mhost-347-3ea14be3-ios-r3` → issue 347, lane ios, round 3.
/// `app-repo-11-ios` → issue 11, lane ios, round 1.
///
/// A trailing `-rN` is the round. The token before the lane is a git sha when
/// it is 7 or more hex characters, and that token is not the issue number even
/// when it is all digits (`mhost-345-47835836-ios` is issue 345, not 47835836).
/// The issue is the rightmost all-digit segment of at most 6 digits before that.
pub fn parse_proof_lane_key(key: &str) -> Option<ProofLaneKey> {
    let (stem, round) = match key.rsplit_once("-r") {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.chars().all(|c| c.is_ascii_digit())
                && (head.ends_with("-ios") || head.ends_with("-android")) =>
        {
            (head, tail.parse::<u32>().ok()?)
        }
        _ => (key, 1),
    };
    let (lane, issue_stem) = if let Some(s) = stem.strip_suffix("-ios") {
        ("ios", s)
    } else {
        let s = stem.strip_suffix("-android")?;
        ("android", s)
    };
    if issue_stem.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = issue_stem.split('-').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 && is_sha_token(parts[parts.len() - 1]) {
        parts.pop();
    }
    let issue = parts.iter().rev().find_map(|seg| {
        if (1..=6).contains(&seg.len()) && seg.chars().all(|c| c.is_ascii_digit()) {
            seg.parse::<i64>().ok()
        } else {
            None
        }
    })?;
    Some(ProofLaneKey { issue, lane, round })
}

/// Short sha embedded in a dispatcher proof key (`m1-347-3ea14be3-android-r3`).
/// Absent for `app-repo-11-ios` style keys.
pub fn proof_lane_sha_token(key: &str) -> Option<&str> {
    let stem = match key.rsplit_once("-r") {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.chars().all(|c| c.is_ascii_digit())
                && (head.ends_with("-ios") || head.ends_with("-android")) =>
        {
            head
        }
        _ => key,
    };
    let issue_stem = stem
        .strip_suffix("-ios")
        .or_else(|| stem.strip_suffix("-android"))?;
    let last = issue_stem.split('-').next_back()?;
    if is_sha_token(last) {
        Some(last)
    } else {
        None
    }
}

pub(super) fn is_sha_token(seg: &str) -> bool {
    seg.len() >= 7 && seg.chars().all(|c| c.is_ascii_hexdigit())
}

pub(crate) fn is_proof_key(key: &str) -> bool {
    parse_proof_lane_key(key).is_some() || key.ends_with("-ios") || key.ends_with("-android")
}

/// `status_repo` is the name workers put on `/status`: a `[[repo]]` name,
/// an `owner/name` slug, or a checkout path. `{name}-atr` is the same repo.
pub(super) fn repo_names_match(status_repo: &str, repo_name: &str) -> bool {
    let status_repo = status_repo.trim();
    let repo_name = repo_name.trim();
    if status_repo.is_empty() || repo_name.is_empty() {
        return false;
    }
    if status_repo.eq_ignore_ascii_case(repo_name) {
        return true;
    }
    let base = status_repo
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(status_repo);
    if base.eq_ignore_ascii_case(repo_name) {
        return true;
    }
    base.strip_suffix("-atr")
        .is_some_and(|s| s.eq_ignore_ascii_case(repo_name))
}

/// Order candidates: free before coding-busy, then most compute headroom,
/// then lighter load, then config order.
pub(super) fn ranked(views: &[WorkerView], ok: impl Fn(&WorkerView) -> bool) -> Vec<usize> {
    ranked_lane(views, None, ok)
}

/// [`ranked`] for one platform lane: within a tier, a worker that lists the
/// lane in `preferred_capabilities` comes first (#663), then the usual
/// headroom, load and config order. `None` ranks exactly like [`ranked`].
fn ranked_lane(
    views: &[WorkerView],
    lane: Option<&str>,
    ok: impl Fn(&WorkerView) -> bool,
) -> Vec<usize> {
    let tier = |v: &WorkerView| match v.avail {
        Avail::Free => 0,
        Avail::CodingBusy => 1,
        _ => 9,
    };
    let mut idx: Vec<usize> = (0..views.len())
        .filter(|i| tier(&views[*i]) < 9 && ok(&views[*i]))
        .collect();
    idx.sort_by_key(|i| lane_rank_key(tier(&views[*i]), &views[*i], *i, lane));
    idx
}

fn rank_key(tier: u8, v: &WorkerView, i: usize) -> (u8, std::cmp::Reverse<i64>, usize, usize) {
    (tier, std::cmp::Reverse(v.headroom), v.load, i)
}

/// [`rank_key`] with the soft lane preference (#663) right after the tier.
fn lane_rank_key(
    tier: u8,
    v: &WorkerView,
    i: usize,
    lane: Option<&str>,
) -> (u8, bool, std::cmp::Reverse<i64>, usize, usize) {
    let (tier, head, load, i) = rank_key(tier, v, i);
    (tier, !v.prefers(lane), head, load, i)
}

pub(super) fn free_only(views: &[WorkerView], lane: Option<&str>, need: SlotNeed) -> Vec<usize> {
    ranked_lane(views, lane, |v| {
        v.avail == Avail::Free && v.can(lane) && v.slots.fits(need, 1)
    })
}

/// The ios and android workers for a split proof (two different workers),
/// from each lane's ranked list. The first pair in list order wins, except
/// that a pair on fewer busy workers, then a pair where more workers get a
/// lane they prefer (#663), comes first. With no preference set this is the
/// first pair in list order: a pair on two free workers would already have
/// been taken by the free-only pass.
fn split_pair(views: &[WorkerView], ios: &[usize], and: &[usize]) -> Option<(usize, usize)> {
    // Fewer busy workers first, then more preferred lanes (lower is better).
    type PairKey = (u8, std::cmp::Reverse<u8>);
    let tier = |i: usize| u8::from(views[i].avail != Avail::Free);
    let mut best: Option<(PairKey, (usize, usize))> = None;
    for &a in ios {
        for &b in and {
            if a == b {
                continue;
            }
            let liked = u8::from(views[a].prefers[0]) + u8::from(views[b].prefers[1]);
            let key = (tier(a) + tier(b), std::cmp::Reverse(liked));
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, (a, b)));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Who gets what. Pure.
///
/// * Coding: one free worker with a free coding slot and a free total slot.
/// * Research: one worker with a free research slot (free, then coding-busy,
///   then proof-busy). Research does not use the total slot.
/// * Proof: two workers that each have a free testing slot, else one worker
///   that has room for both lanes. A full testing or total slot waits.
/// * Nobody: wait (the intake label stays).
///
/// A missing `host.slots` object, or a max of 0, is unlimited, so unset caps
/// keep today's assignment.
pub fn decide(kind: &IntakeKind, views: &[WorkerView]) -> Decision {
    match kind {
        IntakeKind::Coding => match free_only(views, None, SlotNeed::Coding).first() {
            Some(w) => Decision::Assign(vec![Pick {
                lane: None,
                worker: *w,
            }]),
            None => Decision::Wait,
        },
        IntakeKind::Research => {
            let tier = |v: &WorkerView| match v.avail {
                Avail::Free => 0,
                Avail::CodingBusy => 1,
                Avail::ProofBusy => 2,
                Avail::Blocked(_) => 9,
            };
            let mut idx: Vec<usize> = (0..views.len())
                .filter(|i| tier(&views[*i]) < 9 && views[*i].slots.fits(SlotNeed::Research, 1))
                .collect();
            idx.sort_by_key(|i| rank_key(tier(&views[*i]), &views[*i], *i));
            match idx.first() {
                Some(w) => Decision::Assign(vec![Pick {
                    lane: None,
                    worker: *w,
                }]),
                None => Decision::Wait,
            }
        }
        IntakeKind::Review => decide_review(views),
        IntakeKind::Proof => {
            // Two free workers: the soft preference (#663) decides who takes
            // which platform before headroom does.
            let ios_free = free_only(views, Some("ios"), SlotNeed::Testing);
            let and_free = free_only(views, Some("android"), SlotNeed::Testing);
            if let Some((a, b)) = split_pair(views, &ios_free, &and_free) {
                return Decision::Assign(vec![
                    Pick {
                        lane: Some("ios"),
                        worker: a,
                    },
                    Pick {
                        lane: Some("android"),
                        worker: b,
                    },
                ]);
            }
            // Not two free workers: one worker takes both lanes when it has
            // room for two testing tasks.
            let both = ranked(views, |v| {
                v.ios && v.android && v.fits_two && v.slots.fits(SlotNeed::Testing, 2)
            });
            if let Some(w) = both.first() {
                return Decision::Assign(vec![
                    Pick {
                        lane: Some("ios"),
                        worker: *w,
                    },
                    Pick {
                        lane: Some("android"),
                        worker: *w,
                    },
                ]);
            }
            // No single worker covers both (capabilities differ, or one host
            // has only one testing slot): per lane.
            let ios = ranked_lane(views, Some("ios"), |v| {
                v.ios && v.slots.fits(SlotNeed::Testing, 1)
            });
            let and = ranked_lane(views, Some("android"), |v| {
                v.android && v.slots.fits(SlotNeed::Testing, 1)
            });
            if let Some((a, b)) = split_pair(views, &ios, &and) {
                return Decision::Assign(vec![
                    Pick {
                        lane: Some("ios"),
                        worker: a,
                    },
                    Pick {
                        lane: Some("android"),
                        worker: b,
                    },
                ]);
            }
            match ios.first().copied() {
                Some(a)
                    if and.contains(&a)
                        && views[a].fits_two
                        && views[a].slots.fits(SlotNeed::Testing, 2) =>
                {
                    Decision::Assign(vec![
                        Pick {
                            lane: Some("ios"),
                            worker: a,
                        },
                        Pick {
                            lane: Some("android"),
                            worker: a,
                        },
                    ])
                }
                _ => Decision::Wait,
            }
        }
    }
}

/// A review (#356): the CLI lane and the agy lane, each on a worker with a
/// free research slot (reviews are light and never take a testing slot).
/// Both go to one worker when it has room for two, else to two workers, else
/// it waits. Free workers first, then coding-busy, then proof-busy.
fn decide_review(views: &[WorkerView]) -> Decision {
    let tier = |v: &WorkerView| match v.avail {
        Avail::Free => 0,
        Avail::CodingBusy => 1,
        Avail::ProofBusy => 2,
        Avail::Blocked(_) => 9,
    };
    // Both lanes on one worker need two research slots and room for two
    // projected tasks (`fits_two`, as for a proof).
    let ranked_for = |n: u32| {
        let mut idx: Vec<usize> = (0..views.len())
            .filter(|i| {
                tier(&views[*i]) < 9
                    && views[*i].slots.fits(SlotNeed::Research, n)
                    && (n < 2 || views[*i].fits_two)
            })
            .collect();
        idx.sort_by_key(|i| rank_key(tier(&views[*i]), &views[*i], *i));
        idx
    };
    let [cli, agy] = crate::hub_config::REVIEW_LANES;
    if let Some(w) = ranked_for(2).first() {
        return Decision::Assign(vec![
            Pick {
                lane: Some(cli),
                worker: *w,
            },
            Pick {
                lane: Some(agy),
                worker: *w,
            },
        ]);
    }
    let one = ranked_for(1);
    match (one.first(), one.get(1)) {
        (Some(a), Some(b)) => Decision::Assign(vec![
            Pick {
                lane: Some(cli),
                worker: *a,
            },
            Pick {
                lane: Some(agy),
                worker: *b,
            },
        ]),
        _ => Decision::Wait,
    }
}

/// A healthy worker for one lane that is not `exclude` (used to move a lane).
/// Free workers only: moving onto a busy host just relocates the problem.
pub fn pick_other(
    views: &[WorkerView],
    lane: Option<&str>,
    exclude: usize,
    need: SlotNeed,
) -> Option<usize> {
    let ok = |v: &WorkerView| {
        if !v.can(lane) || !v.slots.fits(need, 1) {
            return false;
        }
        match need {
            // Research is light: a busy host can still take it.
            SlotNeed::Research => {
                matches!(v.avail, Avail::Free | Avail::CodingBusy | Avail::ProofBusy)
            }
            SlotNeed::Testing | SlotNeed::Coding => v.avail == Avail::Free,
        }
    };
    let tier = |v: &WorkerView| match v.avail {
        Avail::Free => 0,
        Avail::CodingBusy => 1,
        Avail::ProofBusy => 2,
        Avail::Blocked(_) => 9,
    };
    let mut idx: Vec<usize> = (0..views.len()).filter(|i| ok(&views[*i])).collect();
    idx.sort_by_key(|i| lane_rank_key(tier(&views[*i]), &views[*i], *i, lane));
    idx.into_iter().find(|i| *i != exclude)
}

const GITHUB_INTAKE_OFF: &str = "GitHub intake off";

/// The `[[repo]]` rows a worker reports on `/status` for the GitHub slug
/// `repo`. `None` when it reports no `repos` list at all (older atr).
fn status_repo_rows<'a>(st: &'a Value, repo: &str) -> Option<Vec<&'a Value>> {
    let rows = st.get("repos")?.as_array()?;
    let s = |r: &'a Value, k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("");
    Some(
        rows.iter()
            .filter(|r| {
                s(r, "mode") != "shadow" && s(r, "github").eq_ignore_ascii_case(repo.trim())
            })
            .collect(),
    )
}

/// Why a worker would never start a task for `label` on the GitHub repo
/// `repo`, read from its own `/status`. The hub hands work over by label, and
/// the worker's poller is what picks it up, so a worker that does not watch
/// that label on that repo must not be given the lane. `None` = it watches
/// it, or it does not report enough to tell (older atr: trusted as before).
/// A worker with GitHub intake off altogether is blocked in [`view_for`].
pub fn watch_gap(st: &Value, repo: &str, label: &str) -> Option<String> {
    let rows = status_repo_rows(st, repo)?;
    if rows.is_empty() {
        return Some(format!("has no [[repo]] for {repo}"));
    }
    let live: Vec<&&Value> = rows
        .iter()
        .filter(|r| r.get("enabled").and_then(|v| v.as_bool()) != Some(false))
        .collect();
    if live.is_empty() {
        return Some(format!("its [[repo]] for {repo} is disabled"));
    }
    let watches = live.iter().any(|r| {
        let raw = r.get("label").and_then(|v| v.as_str()).unwrap_or("");
        crate::config::parse_labels(raw)
            .iter()
            .any(|l| l.eq_ignore_ascii_case(label))
    });
    if watches {
        None
    } else {
        Some(format!("does not watch {label} on {repo}"))
    }
}

/// The names a worker's `/status` may put on a task of the GitHub repo
/// `repo`: its own `[[repo]]` names for that slug. The hub's and a worker's
/// `[[repo]] name` for one GitHub repo need not be the same.
pub(super) fn status_repo_names(st: &Value, repo: &str) -> Vec<String> {
    status_repo_rows(st, repo)
        .unwrap_or_default()
        .iter()
        .filter_map(|r| r.get("name").and_then(|v| v.as_str()))
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

/// Availability of one worker from its `/status` (None = unreachable), the
/// hub's own unfinished lanes on it, and the clock. Pure.
pub fn view_for(
    w: &WorkerEntry,
    status: Option<&Value>,
    hub_lanes: &[HubLane],
    hm: (u32, u32),
) -> WorkerView {
    view_for_at(w, status, hub_lanes, hm, None)
}

/// [`view_for`] plus the clock. `now` applies `weekends = false`
/// (Saturday and Sunday, UTC). `hm` is already in the worker's zone.
pub fn view_for_at(
    w: &WorkerEntry,
    status: Option<&Value>,
    hub_lanes: &[HubLane],
    hm: (u32, u32),
    now: Option<jiff::Timestamp>,
) -> WorkerView {
    let prefers = [w.prefers("ios"), w.prefers("android")];
    let blocked = |why: &str| WorkerView {
        avail: Avail::Blocked(why.into()),
        ios: false,
        android: false,
        prefers,
        ..WorkerView::default()
    };
    if !w.enabled {
        return blocked("disabled");
    }
    if w.held() {
        return blocked("draining");
    }
    if now.is_some_and(|t| w.weekend_off(t)) {
        return blocked("weekend off");
    }
    if !w.in_window(hm) {
        return blocked("outside its daytime window");
    }
    let Some(st) = status else {
        return blocked("unreachable");
    };
    if st.pointer("/github_auth/level").and_then(|v| v.as_str()) == Some("fail") {
        return blocked("GitHub auth failing");
    }
    // Hand-over is a GitHub label the worker's own poller picks up. With its
    // GitHub intake off nothing would ever start, so it is not a candidate.
    if st.pointer("/github_auth/level").and_then(|v| v.as_str()) == Some("off") {
        return blocked(GITHUB_INTAKE_OFF);
    }
    if st.get("intake_paused").and_then(|v| v.as_bool()) == Some(true) {
        return blocked("intake paused");
    }
    if w.runner_lock && st.pointer("/runner_lock/held").and_then(|v| v.as_bool()) == Some(true) {
        return blocked("runner lock held");
    }
    if st
        .pointer("/host/waiting")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        return blocked("host gate (load or memory)");
    }
    // Live capabilities veto the config; an older worker without the field
    // is trusted as configured.
    let gap = |lane: &str| {
        if !w.proof {
            return Some(LaneGap::ProofOff);
        }
        if !w.can(lane) {
            return Some(LaneGap::NotConfigured);
        }
        let live = st
            .pointer(&format!("/capabilities/{lane}"))
            .and_then(|v| v.as_bool());
        (live == Some(false)).then_some(LaneGap::NotReported)
    };
    let lane_gap = [gap("ios"), gap("android")];
    // Chat assistant turns (`tg…`, `sl_…`) are not work: they never make a
    // worker busy for hub lanes (#400).
    let mut running: Vec<String> = st
        .get("running")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|k| k.as_str().map(String::from))
                .filter(|k| !crate::telegram::is_assistant_key(k))
                .collect()
        })
        .unwrap_or_default();
    if let Some(tasks) = st.get("tasks").and_then(|v| v.as_array()) {
        for t in tasks {
            if t.get("status").and_then(|s| s.as_str()) == Some("running") {
                if let Some(k) = t.get("key").and_then(|k| k.as_str()) {
                    if !crate::telegram::is_assistant_key(k) && !running.iter().any(|r| r == k) {
                        running.push(k.to_string());
                    }
                }
            }
        }
    }
    let inflight: i64 = st
        .get("providers")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|p| p.get("inflight").and_then(|n| n.as_i64()))
                .sum()
        })
        .unwrap_or(0);
    let mine: Vec<&HubLane> = hub_lanes
        .iter()
        .filter(|l| l.worker == w.name && l.state == "assigned")
        .collect();
    let proof = running.iter().any(|k| is_proof_key(k)) || mine.iter().any(|l| l.kind == "proof");
    // A running review lane (#356) is a light read-only turn, like research
    // on the hub's side: it does not make the worker coding-busy.
    let review_running = running
        .iter()
        .filter(|k| crate::hub_config::review_lane_of_key(k).is_some())
        .count() as i64;
    let coding = mine.iter().any(|l| l.kind == "coding")
        || running
            .iter()
            .any(|k| !is_proof_key(k) && crate::hub_config::review_lane_of_key(k).is_none())
        || inflight > review_running;
    let avail = if proof {
        Avail::ProofBusy
    } else if coding {
        Avail::CodingBusy
    } else {
        Avail::Free
    };
    let mut slots = room_from_status_slots(st.pointer("/host/slots"));
    let slot_max = max_from_status_slots(st.pointer("/host/slots"));
    let mut pending = super::placement::Pending::default();
    // A lane the hub already handed over is not in `host.slots` (or the
    // worker's load) until the worker starts it. Count it here so the next
    // claim does not overfill.
    for lane in &mine {
        let started = !lane.task_key.is_empty() && running.iter().any(|k| k == &lane.task_key);
        if !started {
            reserve_kind(&mut slots, &lane.kind);
            pending.add_kind(&lane.kind);
        }
    }
    WorkerView {
        avail,
        load: running.len().max(inflight.max(0) as usize) + mine.len(),
        ios: lane_gap[0].is_none(),
        android: lane_gap[1].is_none(),
        lane_gap,
        slots,
        slot_max,
        compute: super::placement::compute_from_status(st),
        pending,
        headroom: 0,
        fits_two: true,
        two_why: String::new(),
        prefers,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneOutcome {
    /// Not started, queued, running, or an automatic retry is pending.
    Pending,
    Passed(String),
    Failed(String),
    /// A proof lane whose task ended green while its own verdict is
    /// `NOT PROVEN` or `FLAKY`, or that wrote no verdict line (#362). Final:
    /// no retry and no move; the lane rests `not_proven`.
    NotProven(String),
    /// A proof lane whose verdict is `FAIL` (#362). Final like
    /// [`LaneOutcome::NotProven`] (the lane ran and the change does not
    /// work, so a retry or a move proves nothing new); the lane rests `failed`.
    ProofFailed(String),
}

/// Lane state of a proof lane that did not prove its change (#362).
pub const NOT_PROVEN: &str = "not_proven";

/// Whether a lane must carry a verdict to pass (#362): every proof lane (an
/// `ios`/`android` lane, or a whole-issue lane of kind `proof`).
pub fn needs_verdict(kind: &str, lane: Option<&str>) -> bool {
    // A review lane (#356) answers PASS or CHANGES in its own comment; its
    // lane is over when that answer is in, like research.
    if kind == "review" || lane.is_some_and(|l| crate::hub_config::REVIEW_LANES.contains(&l)) {
        return false;
    }
    kind == "proof" || lane.is_some_and(|l| !l.is_empty())
}

/// Whether a coding lane is held to its verdict (#528): a worker reports a
/// `verdict` field on a coding task only when it targets an existing pull
/// request (#512), whose agent is told to end with a `VERDICT:` line. Its
/// commits are pushed and its comment says the verdict, but the lane passes
/// only on `PASS`. A plain coding task has no such field and passes on
/// delivered work, as before.
fn pr_code_verdict(kind: &str, t: &Value) -> bool {
    kind == "coding" && t.get("verdict").is_some()
}

/// What a green proof lane's verdict means for the lane, read from the
/// worker's `/status` row (`verdict`, `verdict_line`). A worker older than
/// #362 has no `verdict` field at all; a newer one shows null when the
/// agent wrote no verdict line.
pub(super) fn verdict_outcome(t: &Value) -> LaneOutcome {
    let line = t
        .get("verdict_line")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let word = match t.get("verdict") {
        None => {
            return LaneOutcome::NotProven(
                "no verdict: the worker reports none (its atr is older than the lane verdict \
                 rule; upgrade it)"
                    .into(),
            )
        }
        Some(v) => v.as_str().and_then(crate::lane_verdict::Verdict::from_word),
    };
    let shown = |v: crate::lane_verdict::Verdict| {
        if line.is_empty() {
            format!("VERDICT: {}", v.as_str())
        } else {
            line.to_string()
        }
    };
    use crate::lane_verdict::Verdict;
    match word {
        Some(Verdict::Pass) => LaneOutcome::Passed(shown(Verdict::Pass)),
        Some(Verdict::Fail) => LaneOutcome::ProofFailed(shown(Verdict::Fail)),
        Some(v) => LaneOutcome::NotProven(shown(v)),
        None => LaneOutcome::NotProven(
            "no verdict: the lane's final message has no VERDICT line".into(),
        ),
    }
}

/// How a green run that delivered nothing is named, on a worker (the first
/// line of the task's result) and on the hub (the lane's reason) (#299).
pub const NOTHING_DELIVERED: &str = "passed with nothing delivered";

pub(super) const FAIL_OUTCOMES: [&str; 10] = [
    "failed",
    "stalled",
    "error",
    "task_timeout",
    crate::config::PROOF_HARD_FAIL_OUTCOME,
    crate::config::PROOF_NOT_RERUN_OUTCOME,
    "unavailable",
    "interrupted",
    "reaped",
    "cancelled",
];

/// True when a finished run's outcome means the task failed, for a task whose
/// status is `done` or `waiting` (parked). Shared with the worker-side
/// reporter so a pushed `finish`/`fail` agrees with what the hub will read.
pub fn is_fail_outcome(outcome: &str) -> bool {
    FAIL_OUTCOMES.contains(&outcome)
}

/// The lane's task on a worker, read from its `/status`: `(task key, outcome)`.
///
/// `/status` lists tasks newest first. The first match is the current head,
/// so an older round later in the list does not win.
///
/// A proof lane matches when the key parses to this issue and lane
/// (`mhost-347-<sha>-ios-r3`, `app-repo-11-ios`) or, as before, when `issue`
/// is that number and the key ends with `-{lane}`. The repo may be the watch
/// name, `owner/name`, or a checkout path ending in the name or `{name}-atr`.
/// An empty repo is accepted only when the key itself parses to this lane.
/// The whole-issue lane ignores proof keys. Plan/reflect tasks never match.
pub fn lane_outcome(
    status: &Value,
    repo_name: &str,
    issue: i64,
    lane: Option<&str>,
) -> (Option<String>, LaneOutcome) {
    lane_outcome_since(status, repo_name, issue, lane, None)
}

/// When a `/status` task last finished or, while it is queued, running or
/// held, was last written: `finished_at` (#246), else `updated`. A worker
/// older than #246 reports no `finished_at`, and its `updated` also moves on
/// label polls, so that fallback can read an old finish as a new one.
pub(crate) fn task_time(t: &Value) -> Option<jiff::Timestamp> {
    ["finished_at", "updated"]
        .iter()
        .find_map(|f| crate::rfc3339::parse(t.get(*f)?.as_str()?))
}

/// [`task_time`] of the `/status` task row with this key.
pub(crate) fn task_time_of(status: &Value, key: &str) -> Option<jiff::Timestamp> {
    status
        .get("tasks")?
        .as_array()?
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(key))
        .and_then(task_time)
}

/// The time a lane's cutoff (`since`) is compared with (#363): when the
/// task's latest run started (`run_started_at`), else [`task_time`]. A run
/// counts for a cycle only when it started after the lane was handed over:
/// a run that began earlier worked on whatever it had then, and its finish
/// (or a label poll that rewrites `updated` while it runs) must not read as
/// this cycle's result. A task that never ran, and a worker older than
/// #363, fall back to [`task_time`].
pub(crate) fn cycle_time(t: &Value) -> Option<jiff::Timestamp> {
    t.get("run_started_at")
        .and_then(Value::as_str)
        .and_then(crate::rfc3339::parse)
        .or_else(|| task_time(t))
}

/// Like [`lane_outcome`], ignoring tasks whose latest run started (or, with no run start,
/// finished or were last written: [`cycle_time`]) strictly before `since`. This keeps a
/// stale prior-cycle run from closing a fresh cycle.
pub fn lane_outcome_since(
    status: &Value,
    repo_name: &str,
    issue: i64,
    lane: Option<&str>,
    since: Option<&str>,
) -> (Option<String>, LaneOutcome) {
    lane_outcome_any(status, &[repo_name], issue, lane, since)
}

/// Like [`lane_outcome_since`], for a repo the worker may list under any of
/// `repo_names` (the hub's `[[repo]]` name, the worker's own name for the same
/// GitHub slug, the slug itself).
pub fn lane_outcome_any(
    status: &Value,
    repo_names: &[&str],
    issue: i64,
    lane: Option<&str>,
    since: Option<&str>,
) -> (Option<String>, LaneOutcome) {
    lane_outcome_kind(status, repo_names, issue, lane, since, "")
}

/// What a resting task on a coding lane has not delivered, read from its
/// `/status` row (#299). A coding lane is over when its work is on the
/// remote. A worker ends a `pr` or `branch` task `needs_attention` itself
/// when nothing was delivered, so those are judged by their status. A task
/// with another output (`reply` posts nothing for a GitHub issue) rests
/// green with its edits still in the worktree: the worker says so in
/// `undelivered` (`3 uncommitted files`), and that is not a pass. A task
/// with a pull request, a check-only task, and a worker that reports no
/// `undelivered` (older than this rule, or a clean tree) pass as before.
pub(super) fn coding_gap(t: &Value) -> Option<String> {
    let s = |k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    if t.get("check_only").and_then(Value::as_bool) == Some(true) || !s("pr_url").is_empty() {
        return None;
    }
    let left = s("undelivered");
    if left.is_empty() {
        return None;
    }
    Some(match s("output") {
        "" => format!("{left} in the worktree"),
        output => format!("{left} in the worktree (the task's output is {output})"),
    })
}

/// Why a failing task failed, from the grouped view of a worker's `/status`
/// (`groups.failing[].why`: the first line of the task's result).
fn failing_why<'a>(status: &'a Value, key: &str) -> &'a str {
    status
        .pointer("/groups/failing")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .find(|r| r.get("key").and_then(Value::as_str) == Some(key))
        })
        .and_then(|r| r.get("why"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
}

/// [`lane_outcome_any`] for a lane of `kind` (`coding`, `proof`, `research`,
/// or empty when the kind does not matter). A coding lane passes only when
/// its task delivered something: see [`coding_gap`].
pub fn lane_outcome_kind(
    status: &Value,
    repo_names: &[&str],
    issue: i64,
    lane: Option<&str>,
    since: Option<&str>,
    kind: &str,
) -> (Option<String>, LaneOutcome) {
    let Some(tasks) = status.get("tasks").and_then(|v| v.as_array()) else {
        return (None, LaneOutcome::Pending);
    };
    let since_ts = since.and_then(crate::rfc3339::parse);
    let found = tasks.iter().find(|t| {
        if !task_matches_lane(t, repo_names, issue, lane) {
            return false;
        }
        if let Some(cutoff) = since_ts {
            if let Some(at) = cycle_time(t) {
                if at < cutoff {
                    return false;
                }
            }
        }
        true
    });
    let Some(t) = found else {
        return (None, LaneOutcome::Pending);
    };
    let s = |k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    let key = s("key").to_string();
    let status_s = s("status");
    let outcome = s("last_outcome");
    // A worker's `tasks[]` rows carry no reason; its grouped view does, for
    // a failing task. Without it a failed lane and its end-wake said only
    // `needs_attention` (#299).
    let why = match s("why") {
        "" if matches!(status_s, "failed" | "needs_attention" | "cancelled") => {
            failing_why(status, &key)
        }
        own => own,
    };
    let retrying = !s("retry_next_at").is_empty();
    let line = |fallback: &str| {
        let t = if !why.is_empty() {
            why
        } else if !outcome.is_empty() {
            outcome
        } else {
            fallback
        };
        // Sanitized and scrubbed before the cut: this line can reach a
        // public commit status (#408).
        crate::public_text::public_line(t, &[], 200)
    };
    let res = match status_s {
        _ if retrying => LaneOutcome::Pending,
        "failed" | "needs_attention" | "cancelled" => LaneOutcome::Failed(line(status_s)),
        "done" | "waiting" => {
            if FAIL_OUTCOMES.contains(&outcome) {
                LaneOutcome::Failed(line(outcome))
            } else if let Some(gap) = (kind == "coding").then(|| coding_gap(t)).flatten() {
                LaneOutcome::Failed(format!("{NOTHING_DELIVERED}: {gap}"))
            } else if needs_verdict(kind, lane) || pr_code_verdict(kind, t) {
                verdict_outcome(t)
            } else {
                LaneOutcome::Passed(line(status_s))
            }
        }
        _ => LaneOutcome::Pending,
    };
    (Some(key), res)
}

pub(super) fn task_matches_lane(
    t: &Value,
    repo_names: &[&str],
    issue: i64,
    lane: Option<&str>,
) -> bool {
    let key = t.get("key").and_then(|k| k.as_str()).unwrap_or("");
    let role = t.get("role").and_then(|r| r.as_str()).unwrap_or("worker");
    if !(role == "worker" || role.is_empty()) || t.get("parent").is_some_and(|p| !p.is_null()) {
        return false;
    }
    let parsed = parse_proof_lane_key(key);
    let status_repo = t.get("repo").and_then(|r| r.as_str()).unwrap_or("");
    let repo_ok = repo_names.iter().any(|n| repo_names_match(status_repo, n))
        || (status_repo.is_empty()
            && parsed
                .as_ref()
                .is_some_and(|p| p.issue == issue && lane == Some(p.lane)));
    if !repo_ok {
        return false;
    }
    match lane {
        Some(l) => {
            let by_key = parsed
                .as_ref()
                .is_some_and(|p| p.issue == issue && p.lane == l);
            let by_field = t.get("issue").and_then(|i| i.as_i64()) == Some(issue)
                && key.ends_with(&format!("-{l}"));
            by_key || by_field
        }
        None => {
            !is_proof_key(key)
                && crate::hub_config::review_lane_of_key(key).is_none()
                && t.get("issue").and_then(|i| i.as_i64()) == Some(issue)
        }
    }
}

pub(super) fn lane_name(l: &HubLane) -> &str {
    if l.lane.is_empty() {
        "task"
    } else {
        &l.lane
    }
}

/// The single end-wake text. Pure.
pub fn wake_message(repo: &str, issue: i64, verdict: &str, lanes: &[HubLane]) -> String {
    // A cycle that did not pass names the lanes that did not (#362).
    let short: Vec<String> = lanes
        .iter()
        .filter(|l| verdict != "passed" && l.state != "passed")
        .map(|l| format!("{} {}", lane_name(l), l.state))
        .collect();
    let head = if short.is_empty() {
        verdict.to_string()
    } else {
        format!("{verdict} ({})", short.join(", "))
    };
    let mut out =
        format!("atr-hub: {repo}#{issue} {head}\nissue: https://github.com/{repo}/issues/{issue}");
    for l in lanes {
        let key = if l.task_key.is_empty() {
            String::new()
        } else {
            format!(" ({})", l.task_key)
        };
        let detail = if l.detail.is_empty() {
            String::new()
        } else {
            format!(": {}", l.detail.chars().take(200).collect::<String>())
        };
        out.push_str(&format!(
            "\n{}: {} {}{key}{detail}",
            lane_name(l),
            l.worker,
            l.state
        ));
    }
    out
}

/// `failed` when any lane has finally failed. `expired` when any lane hit
/// `[hub] cycle_max_age`. `passed` when every lane passed, `not_proven` when
/// every lane ended and at least one proof lane did not prove its change.
/// A proof issue (any non-empty lane, or `kind = proof`) passes only once both
/// `ios` and `android` rows exist, so one observed success cannot wake before
/// the other lane has been seen. A fail or expiry does not wait for the sibling.
pub fn verdict(lanes: &[HubLane]) -> Option<&'static str> {
    if lanes.is_empty() {
        return None;
    }
    if lanes.iter().any(|l| l.state == "failed") {
        return Some("failed");
    }
    if lanes.iter().any(|l| l.state == "expired") {
        return Some("expired");
    }
    if lanes.iter().any(|l| l.kind == "review") {
        // A review passes only once both review lanes have rows (#356).
        let all = crate::hub_config::REVIEW_LANES
            .iter()
            .all(|r| lanes.iter().any(|l| l.lane == *r));
        if !all {
            return None;
        }
        return lanes
            .iter()
            .all(|l| l.state == "passed")
            .then_some("passed");
    }
    let proof = lanes
        .iter()
        .any(|l| l.kind == "proof" || !l.lane.is_empty());
    if proof {
        let has_ios = lanes.iter().any(|l| l.lane == "ios");
        let has_android = lanes.iter().any(|l| l.lane == "android");
        if !has_ios || !has_android {
            return None;
        }
    }
    // A lane that did not prove its change ends the cycle `not_proven` once
    // every lane has ended (#362); it never reads as passed.
    if lanes
        .iter()
        .all(|l| l.state == "passed" || l.state == NOT_PROVEN)
    {
        if lanes.iter().any(|l| l.state == NOT_PROVEN) {
            return Some(NOT_PROVEN);
        }
        return Some("passed");
    }
    None
}

/// Age of a cycle relative to `now`, measured from the earliest `created`
/// timestamp across its lanes.
pub fn cycle_age(lanes: &[HubLane], now: jiff::Timestamp) -> Option<Duration> {
    let earliest = lanes
        .iter()
        .filter_map(|l| crate::rfc3339::parse(&l.created))
        .min()?;
    let secs = now.duration_since(earliest).as_secs_f64();
    if secs <= 0.0 {
        Some(Duration::ZERO)
    } else {
        Some(Duration::from_secs_f64(secs))
    }
}

pub(super) struct ObservedTask {
    pub(super) repo: String,
    pub(super) issue: i64,
    pub(super) lane: String,
    pub(super) round: u32,
    pub(super) key: String,
    pub(super) worker: String,
    pub(super) label: String,
    /// `needs_attention` / in flight: owed a wake even with no time field.
    pub(super) live: bool,
    /// Finished ([`task_time`]) within [`OBSERVED_FRESH_HOURS`], so a missed
    /// finish or fail is still caught.
    pub(super) fresh: bool,
    /// Terminal failure (`failed` / fail outcome on `done` or `waiting`).
    /// A lone fresh failure still opens a cycle so the missed wake is sent.
    /// A lone fresh success does not: verdict waits for the other lane and
    /// would block a new claim while one host is down.
    pub(super) terminal_fail: bool,
}

pub(super) fn updated_is_fresh(updated: Option<jiff::Timestamp>) -> bool {
    let Some(updated) = updated else {
        return false;
    };
    let age = jiff::Timestamp::now().duration_since(updated);
    age <= jiff::SignedDuration::from_hours(OBSERVED_FRESH_HOURS)
}

pub(super) fn observed_terminal_fail(status: &str, t: &Value) -> bool {
    if matches!(status, "failed" | "cancelled") {
        return true;
    }
    if status != "done" && status != "waiting" {
        return false;
    }
    let outcome = t
        .get("last_outcome")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    FAIL_OUTCOMES.contains(&outcome)
}

/// Seed an issue when a lane is still in flight, when any fresh lane has
/// already failed, or when a fresh proof pair (ios and android) is present.
/// A single parked success inside the freshness window must not open a cycle:
/// [`verdict`] waits for the missing lane, and claim would then skip the
/// issue even though one host is down and the work is not running.
pub(super) fn issue_should_seed(chosen: &[ObservedTask], repo: &str, issue: i64) -> bool {
    let rows: Vec<&ObservedTask> = chosen
        .iter()
        .filter(|o| o.repo == repo && o.issue == issue)
        .collect();
    if rows.iter().any(|o| o.live) {
        return true;
    }
    let fresh: Vec<&ObservedTask> = rows.into_iter().filter(|o| o.fresh).collect();
    if fresh.is_empty() {
        return false;
    }
    if fresh.iter().any(|o| o.terminal_fail) {
        return true;
    }
    let proof = fresh.iter().any(|o| !o.lane.is_empty());
    if !proof {
        return true;
    }
    let has = |lane: &str| fresh.iter().any(|o| o.lane == lane);
    has("ios") && has("android")
}
