//! SEQUENTIA: how final a confirmed transaction is, and the asset its fee is paid in.
//!
//! A Sequentia block is final against every competing Sequentia block once the
//! staking committee has certified it, and it is never final against Bitcoin:
//! every block names the Bitcoin block it is anchored to, and if Bitcoin
//! reorganises that block away the Sequentia block leaves the chain with it, at
//! any depth. A transaction's status therefore carries both halves:
//!
//! - `bitcoin_anchor`: the Bitcoin block the transaction's block is anchored to,
//!   and its depth, counted in Bitcoin blocks from the anchor up to the one the
//!   newest Sequentia block is anchored to (both counted, so the newest anchor
//!   is depth 1). Read from the index, and held against the node's own check of
//!   that newest anchor on Bitcoin's best chain (`getanchorstatus`), which the
//!   main loop asks for: the headers say what each block is anchored to, and
//!   only the node, through its Bitcoin daemon, whether Bitcoin still holds it.
//!   The depth is 0 while the node finds the newest anchor off Bitcoin's best
//!   chain. The node tells no Bitcoin height past that anchor, so the Bitcoin
//!   blocks mined since it are not counted.
//! - `certification`: whether the committee certified the block, as the node
//!   judges it (`getblockheader`: `poscertified`, `poscountersigs`,
//!   `posquorum`). The quorum depends on the stake registered before the block,
//!   which this indexer never sees, so it asks the node, once per block.

use std::collections::HashMap;
use std::convert::TryFrom;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use elements::BlockHash;
use serde_json::Value;

pub use crate::util::fees::fees_by_asset;

/// The Bitcoin block a Sequentia block is anchored to.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct AnchorStatus {
    pub height: u32,
    pub hash: BlockHash,
    /// Bitcoin blocks from this anchor up to the newest Sequentia block's
    /// anchor, both counted; 0 while the node finds that newest anchor off
    /// Bitcoin's best chain, as nothing is then known to be built on this one.
    pub depth: u32,
    /// The node's check of the newest Sequentia block's anchor, the one the
    /// depth is counted up to, against its Bitcoin daemon. Left out when the
    /// node has given none for that anchor (it is not asked on a chain without
    /// anchors, and the answer is dropped once it is old).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tip_anchor_status: Option<AnchorCheck>,
}

/// What the node's Bitcoin daemon says of an anchor (`getanchorstatus`,
/// `anchorstatus`).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AnchorCheck {
    /// On Bitcoin's best chain, at the height the block names.
    Ok,
    /// Unknown to the Bitcoin daemon.
    NotFound,
    /// Known, and no longer on Bitcoin's best chain.
    Stale,
    /// On Bitcoin's best chain at another height than the block names.
    HeightMismatch,
    /// The Bitcoin daemon could not be asked.
    NoConnection,
    /// The node does not check anchors (`-validateanchor=0`).
    NotValidated,
}

impl AnchorCheck {
    fn from_node(status: &str) -> Option<Self> {
        Some(match status {
            "ok" => AnchorCheck::Ok,
            "not_found" => AnchorCheck::NotFound,
            "stale" => AnchorCheck::Stale,
            "height_mismatch" => AnchorCheck::HeightMismatch,
            "no_connection" => AnchorCheck::NoConnection,
            "not_validated" => AnchorCheck::NotValidated,
            _ => return None,
        })
    }

    /// The Bitcoin daemon answered, and the anchor is not on its best chain.
    /// (When it could not be asked, or is not, nothing is known either way.)
    pub fn is_orphaned(self) -> bool {
        matches!(
            self,
            AnchorCheck::NotFound | AnchorCheck::Stale | AnchorCheck::HeightMismatch
        )
    }
}

/// The node's check of its own tip's anchor: the anchor, and what its Bitcoin
/// daemon says of it.
#[derive(Debug, Clone, PartialEq)]
pub struct TipAnchorCheck {
    pub height: u32,
    pub hash: BlockHash,
    pub check: AnchorCheck,
}

/// Read a node `getanchorstatus` answer. `None` when it does not read as one:
/// an older node's, or a status this indexer does not know.
pub fn tip_anchor_check_from_json(v: &Value) -> Option<TipAnchorCheck> {
    Some(TipAnchorCheck {
        height: u32::try_from(v.get("anchorheight")?.as_u64()?).ok()?,
        hash: v.get("anchorhash")?.as_str()?.parse().ok()?,
        check: AnchorCheck::from_node(v.get("anchorstatus")?.as_str()?)?,
    })
}

/// How long the node's check of its tip's anchor is used for. The main loop
/// asks every few seconds; a check older than this is one the loop has not
/// been able to renew, and says nothing of Bitcoin now.
const TIP_ANCHOR_CHECK_MAX_AGE: Duration = Duration::from_secs(60);

/// The node's latest check of its tip's anchor, kept by the main loop.
pub struct TipAnchorCheckCache {
    latest: RwLock<Option<(TipAnchorCheck, Instant)>>,
}

impl TipAnchorCheckCache {
    pub fn new() -> Self {
        TipAnchorCheckCache { latest: RwLock::new(None) }
    }

    /// Keep the node's answer, or forget the last one when it gave none.
    pub fn set(&self, check: Option<TipAnchorCheck>) {
        *self.latest.write().unwrap() = check.map(|c| (c, Instant::now()));
    }

    /// The latest check, unless it is too old to go by.
    pub fn get(&self) -> Option<TipAnchorCheck> {
        self.fresh(TIP_ANCHOR_CHECK_MAX_AGE)
    }

    fn fresh(&self, max_age: Duration) -> Option<TipAnchorCheck> {
        match &*self.latest.read().unwrap() {
            Some((check, at)) if at.elapsed() <= max_age => Some(check.clone()),
            _ => None,
        }
    }
}

/// The staking committee's certification of a Sequentia block.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Certification {
    pub certified: bool,
    /// Committee members whose signatures the block's certificate carries.
    pub signers: u32,
    /// Signatures the block needed, when the node knows it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub quorum: Option<u32>,
}

/// Read a node `getblockheader` (verbose) answer. `None` on a chain without
/// proof of stake, whose headers carry no `poscertified`.
pub fn certification_from_header_json(h: &Value) -> Option<Certification> {
    let certified = h.get("poscertified")?.as_bool()?;
    let signers = h.get("poscountersigs").and_then(Value::as_u64).unwrap_or(0) as u32;
    let quorum = h.get("posquorum").and_then(Value::as_u64).map(|q| q as u32);
    Some(Certification { certified, signers, quorum })
}

/// Depth of an anchor at `anchor_height` when the newest block is anchored at
/// `tip_anchor_height`. Anchors never go backwards along a chain, so the tip's
/// is at least as high; a lower one (an index caught mid-reorg) reads as 1.
pub fn anchor_depth(anchor_height: u32, tip_anchor_height: u32) -> u32 {
    tip_anchor_height.saturating_sub(anchor_height) + 1
}

/// Certifications by block hash. A block's certification never changes once
/// the node knows its quorum (it is judged against the stake its parent
/// leaves), so those are kept; an answer without a quorum is asked again.
pub struct CertificationCache {
    known: RwLock<HashMap<BlockHash, Option<Certification>>>,
}

const CERTIFICATION_CACHE_MAX: usize = 100_000;

impl CertificationCache {
    pub fn new() -> Self {
        CertificationCache { known: RwLock::new(HashMap::new()) }
    }

    pub fn get(&self, hash: &BlockHash) -> Option<Option<Certification>> {
        self.known.read().unwrap().get(hash).cloned()
    }

    pub fn put(&self, hash: BlockHash, c: Option<Certification>) {
        // Final answers only: no PoS on this chain, or a known quorum.
        if c.as_ref().map_or(true, |c| c.quorum.is_some()) {
            let mut known = self.known.write().unwrap();
            if known.len() >= CERTIFICATION_CACHE_MAX {
                known.clear();
            }
            known.insert(hash, c);
        }
    }
}

/// A block's anchor with its depth, given the newest indexed block's anchor
/// and the node's check of its own tip's anchor.
///
/// The check counts only when it is of the very anchor the depth is counted up
/// to: the node's tip and the index's may be a block apart, and a check of
/// another anchor says nothing of this one. While it finds that anchor off
/// Bitcoin's best chain the depth is 0: the headers still give a difference of
/// heights, but it is counted up to a Bitcoin block that Bitcoin has dropped.
pub fn anchor_status(
    anchor: Option<(u32, BlockHash)>,
    tip_anchor: Option<(u32, BlockHash)>,
    tip_check: Option<&TipAnchorCheck>,
) -> Option<AnchorStatus> {
    let (height, hash) = anchor?;
    let tip_anchor_status = match (tip_anchor, tip_check) {
        (Some((tip_height, tip_hash)), Some(c)) if c.height == tip_height && c.hash == tip_hash => Some(c.check),
        _ => None,
    };
    let depth = match tip_anchor_status {
        Some(check) if check.is_orphaned() => 0,
        _ => anchor_depth(height, tip_anchor.map_or(height, |(tip_height, _)| tip_height)),
    };
    Some(AnchorStatus { height, hash, depth, tip_anchor_status })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn certification_reads_the_node_header() {
        let c = certification_from_header_json(&json!({
            "hash": "00", "poscountersigs": 3, "posquorum": 2, "poscertified": true
        }))
        .unwrap();
        assert_eq!(c, Certification { certified: true, signers: 3, quorum: Some(2) });

        // Below the quorum: not certified (an escaping-stall block).
        let c = certification_from_header_json(&json!({
            "poscountersigs": 1, "posquorum": 2, "poscertified": false
        }))
        .unwrap();
        assert!(!c.certified);

        // Quorum not known yet: reported, and not kept.
        let c = certification_from_header_json(&json!({"poscountersigs": 3, "poscertified": false})).unwrap();
        assert_eq!(c.quorum, None);
        let cache = CertificationCache::new();
        let h: BlockHash = "0000000000000000000000000000000000000000000000000000000000000001".parse().unwrap();
        cache.put(h, Some(c));
        assert_eq!(cache.get(&h), None);

        // A chain without proof of stake.
        assert_eq!(certification_from_header_json(&json!({"height": 5})), None);
        cache.put(h, None);
        assert_eq!(cache.get(&h), Some(None));
    }

    #[test]
    fn anchor_status_goes_by_the_node_check_of_the_tip_anchor() {
        let h: BlockHash = "0000000000000000000000000000000000000000000000000000000000000002".parse().unwrap();
        let tip: BlockHash = "0000000000000000000000000000000000000000000000000000000000000003".parse().unwrap();
        let other: BlockHash = "0000000000000000000000000000000000000000000000000000000000000004".parse().unwrap();
        let check = |height, hash, check| TipAnchorCheck { height, hash, check };
        let status = |c: &TipAnchorCheck| anchor_status(Some((10, h)), Some((12, tip)), Some(c)).unwrap();

        // The node's Bitcoin daemon holds the newest anchor: the depth stands.
        let a = status(&check(12, tip, AnchorCheck::Ok));
        assert_eq!((a.depth, a.tip_anchor_status), (3, Some(AnchorCheck::Ok)));
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            json!({"height": 10, "hash": h.to_string(), "depth": 3, "tip_anchor_status": "ok"})
        );

        // Bitcoin has dropped it: there is no depth to report.
        for orphaned in [AnchorCheck::Stale, AnchorCheck::NotFound, AnchorCheck::HeightMismatch].iter() {
            let a = status(&check(12, tip, *orphaned));
            assert_eq!((a.depth, a.tip_anchor_status), (0, Some(*orphaned)));
        }
        assert_eq!(
            serde_json::to_value(&status(&check(12, tip, AnchorCheck::HeightMismatch))).unwrap()["tip_anchor_status"],
            "height_mismatch"
        );

        // Nothing known either way: the headers' depth, marked as unchecked.
        for unknown in [AnchorCheck::NoConnection, AnchorCheck::NotValidated].iter() {
            let a = status(&check(12, tip, *unknown));
            assert_eq!((a.depth, a.tip_anchor_status), (3, Some(*unknown)));
        }

        // A check of another anchor (the node's tip is not the index's) says
        // nothing of this one, whatever it found.
        for c in [check(12, other, AnchorCheck::Stale), check(13, tip, AnchorCheck::Stale), check(13, other, AnchorCheck::Ok)].iter() {
            let a = status(c);
            assert_eq!((a.depth, a.tip_anchor_status), (3, None));
        }
    }

    #[test]
    fn tip_anchor_check_reads_the_node_answer() {
        let hash = "00000000000000000000000000000000000000000000000000000000000000aa";
        let answer = |status: &str| json!({
            "validateanchor": true, "tipheight": 7313, "anchorheight": 143437,
            "anchorhash": hash, "anchorstatus": status, "lastposfinalreject": 0,
        });
        let c = tip_anchor_check_from_json(&answer("ok")).unwrap();
        assert_eq!(c, TipAnchorCheck { height: 143437, hash: hash.parse().unwrap(), check: AnchorCheck::Ok });
        for (text, check) in [
            ("not_found", AnchorCheck::NotFound),
            ("stale", AnchorCheck::Stale),
            ("height_mismatch", AnchorCheck::HeightMismatch),
            ("no_connection", AnchorCheck::NoConnection),
            ("not_validated", AnchorCheck::NotValidated),
        ]
        .iter()
        {
            assert_eq!(tip_anchor_check_from_json(&answer(text)).unwrap().check, *check);
            assert_eq!(serde_json::to_value(check).unwrap(), json!(text));
        }
        assert!(AnchorCheck::Stale.is_orphaned() && !AnchorCheck::Ok.is_orphaned());
        assert!(!AnchorCheck::NoConnection.is_orphaned() && !AnchorCheck::NotValidated.is_orphaned());

        // Answers that do not read: a status not known here, a field missing
        // or of another type, a node error object, a chain without anchors.
        assert_eq!(tip_anchor_check_from_json(&answer("a_new_status")), None);
        for field in ["anchorheight", "anchorhash", "anchorstatus"].iter() {
            let mut a = answer("ok");
            a.as_object_mut().unwrap().remove(*field);
            assert_eq!(tip_anchor_check_from_json(&a), None, "{}", field);
        }
        let mut a = answer("ok");
        a["anchorhash"] = json!("not a hash");
        assert_eq!(tip_anchor_check_from_json(&a), None);
        let mut a = answer("ok");
        a["anchorheight"] = json!(-1);
        assert_eq!(tip_anchor_check_from_json(&a), None);
        assert_eq!(tip_anchor_check_from_json(&json!(null)), None);
        assert_eq!(tip_anchor_check_from_json(&json!({"chain": "liquidregtest"})), None);
    }

    #[test]
    fn tip_anchor_check_is_dropped_when_old_or_withdrawn() {
        let hash: BlockHash = "00000000000000000000000000000000000000000000000000000000000000aa".parse().unwrap();
        let check = TipAnchorCheck { height: 5, hash, check: AnchorCheck::Ok };
        let cache = TipAnchorCheckCache::new();
        assert_eq!(cache.get(), None);
        cache.set(Some(check.clone()));
        assert_eq!(cache.get(), Some(check.clone()));
        // Older than it may be: not gone by.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(cache.fresh(Duration::from_millis(1)), None);
        assert_eq!(cache.fresh(Duration::from_secs(60)), Some(check));
        // The node gave no answer: the last one is not kept.
        cache.set(None);
        assert_eq!(cache.get(), None);
    }

    #[test]
    fn depth_counts_both_ends() {
        assert_eq!(anchor_depth(100, 100), 1);
        assert_eq!(anchor_depth(100, 102), 3);
        assert_eq!(anchor_depth(103, 102), 1);
    }

    #[test]
    fn anchor_status_and_unconfirmed_status_json() {
        let h: BlockHash = "0000000000000000000000000000000000000000000000000000000000000002".parse().unwrap();
        let tip: BlockHash = "0000000000000000000000000000000000000000000000000000000000000003".parse().unwrap();
        // Without a check from the node, the answer is the headers' alone.
        let a = anchor_status(Some((10, h)), Some((12, tip)), None).unwrap();
        assert_eq!(serde_json::to_value(&a).unwrap(), json!({"height": 10, "hash": h.to_string(), "depth": 3}));
        assert_eq!(anchor_status(None, Some((12, tip)), None), None);
        // A block whose own anchor is the newest.
        assert_eq!(anchor_status(Some((12, tip)), Some((12, tip)), None).unwrap().depth, 1);
        // No tip anchor to count up to (an index without one yet).
        assert_eq!(anchor_status(Some((10, h)), None, None).unwrap().depth, 1);
        // An unconfirmed status carries neither field.
        let s = crate::util::TransactionStatus::from(None);
        assert_eq!(serde_json::to_value(&s).unwrap(), json!({"confirmed": false}));
    }
}
