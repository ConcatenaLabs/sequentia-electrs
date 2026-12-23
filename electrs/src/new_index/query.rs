use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use crate::chain::{Network, OutPoint, Transaction, TxOut, Txid};
#[cfg(feature = "sequentia")]
use crate::chain::BlockHash;
use crate::config::Config;
use crate::daemon::{Daemon, SubmitPackageResult};
use crate::errors::*;
use crate::new_index::{ChainQuery, Mempool, ScriptStats, SpendingInput, Utxo};
use crate::util::{is_spendable, BlockId, Bytes, TransactionStatus};

use electrs_macros::trace;

#[cfg(feature = "liquid")]
use crate::{
    chain::AssetId,
    elements::{ebcompact::TxidCompat, lookup_asset, AssetRegistry, AssetSorting, LiquidAsset},
};

const FEE_ESTIMATES_TTL: u64 = 60; // seconds

const CONF_TARGETS: [u16; 28] = [
    1u16, 2u16, 3u16, 4u16, 5u16, 6u16, 7u16, 8u16, 9u16, 10u16, 11u16, 12u16, 13u16, 14u16, 15u16,
    16u16, 17u16, 18u16, 19u16, 20u16, 21u16, 22u16, 23u16, 24u16, 25u16, 144u16, 504u16, 1008u16,
];

pub struct Query {
    chain: Arc<ChainQuery>, // TODO: should be used as read-only
    mempool: Arc<RwLock<Mempool>>,
    daemon: Arc<Daemon>,
    config: Arc<Config>,
    cached_estimates: RwLock<(HashMap<u16, f64>, Option<Instant>)>,
    cached_relayfee: RwLock<Option<f64>>,
    #[cfg(feature = "liquid")]
    asset_db: Option<Arc<RwLock<AssetRegistry>>>,
    #[cfg(feature = "sequentia")]
    certifications: crate::elements::finality::CertificationCache,
    #[cfg(feature = "sequentia")]
    tip_anchor_check: crate::elements::finality::TipAnchorCheckCache,
}

impl Query {
    #[cfg(not(feature = "liquid"))]
    pub fn new(
        chain: Arc<ChainQuery>,
        mempool: Arc<RwLock<Mempool>>,
        daemon: Arc<Daemon>,
        config: Arc<Config>,
    ) -> Self {
        Query {
            chain,
            mempool,
            daemon,
            config,
            cached_estimates: RwLock::new((HashMap::new(), None)),
            cached_relayfee: RwLock::new(None),
        }
    }

    pub fn chain(&self) -> &ChainQuery {
        &self.chain
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn network(&self) -> Network {
        self.config.network_type
    }

    pub fn mempool(&self) -> RwLockReadGuard<'_, Mempool> {
        self.mempool.read().unwrap()
    }

    // SEQUENTIA: chain finality / checkpoint info passthrough.
    #[cfg(feature = "sequentia")]
    pub fn get_checkpoint_info(&self) -> Result<serde_json::Value> {
        self.daemon.get_checkpoint_info()
    }

    // SEQUENTIA: tip anchor status passthrough (getanchorstatus).
    #[cfg(feature = "sequentia")]
    pub fn get_anchor_status(&self) -> Result<serde_json::Value> {
        self.daemon.get_anchor_status()
    }

    // SEQUENTIA: ask the node whether Bitcoin still holds the anchor of its
    // tip, and keep the answer for the statuses to go by (elements/finality.rs).
    // Called from the main loop after the index is brought up to the node's
    // tip, never from a request. A chain whose headers carry no anchor has no
    // such check, and its node is not asked; a node that cannot answer (an
    // older one, or one whose chain has anchoring off) leaves the statuses as
    // the headers alone give them.
    #[cfg(feature = "sequentia")]
    pub fn update_tip_anchor_check(&self) {
        use crate::elements::finality;
        let check = match self.chain.tip_anchor() {
            Some(_) => match self.daemon.get_anchor_status_once() {
                Ok(answer) => finality::tip_anchor_check_from_json(&answer),
                Err(e) => {
                    debug!("no anchor status from the node: {}", e);
                    None
                }
            },
            None => None,
        };
        self.tip_anchor_check.set(check);
    }

    #[trace]
    pub fn broadcast_raw(&self, txhex: &str) -> Result<Txid> {
        let txid = self.daemon.broadcast_raw(txhex)?;
        // Index it right away. Whatever it replaces (Replace-By-Fee) is
        // evicted with it; if this fails, the next poll indexes it.
        if let Err(e) = Mempool::add_by_txid(&self.mempool, &self.daemon, txid) {
            debug!("broadcast tx {} is not indexed yet: {}", txid, e);
        }
        Ok(txid)
    }

    #[trace]
    pub fn submit_package(
        &self,
        txhex: Vec<String>,
        maxfeerate: Option<f64>,
        maxburnamount: Option<f64>,
    ) -> Result<SubmitPackageResult> {
        self.daemon.submit_package(txhex, maxfeerate, maxburnamount)
    }

    #[trace]
    pub fn utxo(&self, scripthash: &[u8]) -> Result<Vec<Utxo>> {
        let mut utxos = self.chain.utxo(scripthash, self.config.utxos_limit)?;
        let mempool = self.mempool();
        utxos.retain(|utxo| !mempool.has_spend(&OutPoint::from(utxo)));
        utxos.extend(mempool.utxo(scripthash));
        Ok(utxos)
    }

    #[trace]
    pub fn history_txids(&self, scripthash: &[u8], limit: usize) -> Vec<(Txid, Option<BlockId>)> {
        let confirmed_txids = self.chain.history_txids(scripthash, limit);
        let confirmed_len = confirmed_txids.len();
        let confirmed_txids = confirmed_txids.into_iter().map(|(tx, b)| (tx, Some(b)));

        let mempool_txids = self
            .mempool()
            .history_txids(scripthash, limit - confirmed_len)
            .into_iter()
            .map(|tx| (tx, None));

        confirmed_txids.chain(mempool_txids).collect()
    }

    pub fn stats(&self, scripthash: &[u8]) -> (ScriptStats, ScriptStats) {
        (
            self.chain.stats(scripthash),
            self.mempool().stats(scripthash),
        )
    }

    #[trace]
    pub fn lookup_txn(&self, txid: &Txid) -> Option<Transaction> {
        self.chain
            .lookup_txn(txid, None)
            .or_else(|| self.mempool().lookup_txn(txid))
    }

    #[trace]
    pub fn lookup_raw_txn(&self, txid: &Txid) -> Option<Bytes> {
        self.chain
            .lookup_raw_txn(txid, None)
            .or_else(|| self.mempool().lookup_raw_txn(txid))
    }

    /// The outputs `outpoints` name, from the mempool or the chain. An
    /// outpoint neither holds an output for is left out of the answer: a
    /// transaction may spend an outpoint that no transaction made (a
    /// consensus-special spend), and showing it must not fail.
    #[trace]
    pub fn lookup_txos(&self, outpoints: BTreeSet<OutPoint>) -> HashMap<OutPoint, TxOut> {
        // the mempool lookup internally looks up confirmed txos as well
        self.mempool().lookup_available_txos(outpoints)
    }

    #[trace]
    pub fn lookup_spend(&self, outpoint: &OutPoint) -> Option<SpendingInput> {
        self.chain
            .lookup_spend(outpoint)
            .or_else(|| self.mempool().lookup_spend(outpoint))
    }

    #[trace]
    pub fn lookup_tx_spends(&self, tx: &Transaction) -> Vec<Option<SpendingInput>> {
        let txid = tx.compute_txid();
        let outpoints = tx
            .output
            .iter()
            .enumerate()
            .filter(|(_, txout)| is_spendable(txout))
            .map(|(vout, _)| OutPoint::new(txid, vout as u32))
            .collect::<BTreeSet<_>>();

        // First fetch all confirmed spends using a MultiGet operation,
        // then fall back to the mempool for any outpoints not spent on-chain
        let mut chain_spends = self.chain.lookup_spends(outpoints);
        let mempool = self.mempool();
        tx.output
            .iter()
            .enumerate()
            .map(|(vout, txout)| {
                if is_spendable(txout) {
                    let outpoint = OutPoint::new(txid, vout as u32);
                    chain_spends
                        .remove(&outpoint)
                        .or_else(|| mempool.lookup_spend(&outpoint))
                } else {
                    None
                }
            })
            .collect()
    }

    #[trace]
    pub fn get_tx_status(&self, txid: &Txid) -> TransactionStatus {
        TransactionStatus::from(self.chain.tx_confirming_block(txid))
    }

    // SEQUENTIA: the anchor and the certification of a block on the best
    // chain (elements/finality.rs). The anchor comes from the index; the
    // certification from the node, once per block. A node that cannot answer
    // leaves the certification out rather than delaying the response.
    #[cfg(feature = "sequentia")]
    pub fn block_finality(
        &self,
        hash: &BlockHash,
    ) -> (
        Option<crate::elements::finality::AnchorStatus>,
        Option<crate::elements::finality::Certification>,
    ) {
        use crate::elements::finality;
        let (anchor, tip_anchor) = self.chain.anchors(hash);
        let certification = match self.certifications.get(hash) {
            Some(c) => c,
            None => match self.daemon.getblockheader_json_once(hash) {
                Ok(h) => {
                    let c = finality::certification_from_header_json(&h);
                    self.certifications.put(*hash, c.clone());
                    c
                }
                Err(e) => {
                    debug!("no certification for block {}: {}", hash, e);
                    None
                }
            },
        };
        let tip_check = self.tip_anchor_check.get();
        (
            finality::anchor_status(anchor, tip_anchor, tip_check.as_ref()),
            certification,
        )
    }

    // SEQUENTIA: a confirmed status with its block's anchor and certification.
    #[cfg(feature = "sequentia")]
    pub fn add_finality(&self, status: &mut TransactionStatus) {
        if let (true, Some(hash)) = (status.confirmed, status.block_hash) {
            let (anchor, certification) = self.block_finality(&hash);
            status.bitcoin_anchor = anchor;
            status.certification = certification;
        }
    }

    #[cfg(feature = "sequentia")]
    pub fn get_tx_status_with_finality(&self, txid: &Txid) -> TransactionStatus {
        let mut status = self.get_tx_status(txid);
        self.add_finality(&mut status);
        status
    }

    #[trace]
    pub fn get_mempool_tx_fee(&self, txid: &Txid) -> Option<u64> {
        self.mempool().get_tx_fee(txid)
    }

    #[trace]
    pub fn has_unconfirmed_parents(&self, txid: &Txid) -> bool {
        self.mempool().has_unconfirmed_parents(txid)
    }

    #[trace]
    pub fn estimate_fee(&self, conf_target: u16) -> Option<f64> {
        if self.config.network_type.is_regtest() {
            return self.get_relayfee().ok();
        }
        if let (ref cache, Some(cache_time)) = *self.cached_estimates.read().unwrap() {
            if cache_time.elapsed() < Duration::from_secs(FEE_ESTIMATES_TTL) {
                return cache.get(&conf_target).copied();
            }
        }

        self.update_fee_estimates();
        self.cached_estimates
            .read()
            .unwrap()
            .0
            .get(&conf_target)
            .copied()
    }

    #[trace]
    pub fn estimate_fee_map(&self) -> HashMap<u16, f64> {
        if let (ref cache, Some(cache_time)) = *self.cached_estimates.read().unwrap() {
            if cache_time.elapsed() < Duration::from_secs(FEE_ESTIMATES_TTL) {
                return cache.clone();
            }
        }

        self.update_fee_estimates();
        self.cached_estimates.read().unwrap().0.clone()
    }

    #[trace]
    fn update_fee_estimates(&self) {
        match self.daemon.estimatesmartfee_batch(&CONF_TARGETS) {
            Ok(estimates) => {
                *self.cached_estimates.write().unwrap() = (estimates, Some(Instant::now()));
            }
            Err(err) => {
                warn!("failed estimating feerates: {:?}", err);
            }
        }
    }

    #[trace]
    pub fn get_relayfee(&self) -> Result<f64> {
        if let Some(cached) = *self.cached_relayfee.read().unwrap() {
            return Ok(cached);
        }

        let relayfee = self.daemon.get_relayfee()?;
        self.cached_relayfee.write().unwrap().replace(relayfee);
        Ok(relayfee)
    }

    #[cfg(feature = "liquid")]
    pub fn new(
        chain: Arc<ChainQuery>,
        mempool: Arc<RwLock<Mempool>>,
        daemon: Arc<Daemon>,
        config: Arc<Config>,
        asset_db: Option<Arc<RwLock<AssetRegistry>>>,
    ) -> Self {
        Query {
            chain,
            mempool,
            daemon,
            config,
            asset_db,
            cached_estimates: RwLock::new((HashMap::new(), None)),
            cached_relayfee: RwLock::new(None),
            #[cfg(feature = "sequentia")]
            certifications: crate::elements::finality::CertificationCache::new(),
            #[cfg(feature = "sequentia")]
            tip_anchor_check: crate::elements::finality::TipAnchorCheckCache::new(),
        }
    }

    #[cfg(feature = "liquid")]
    #[trace]
    pub fn lookup_asset(&self, asset_id: &AssetId) -> Result<Option<LiquidAsset>> {
        lookup_asset(&self, self.asset_db.as_ref(), asset_id, None)
    }

    #[cfg(feature = "liquid")]
    #[trace]
    pub fn list_registry_assets(
        &self,
        start_index: usize,
        limit: usize,
        sorting: AssetSorting,
    ) -> Result<(usize, Vec<LiquidAsset>)> {
        let asset_db = match &self.asset_db {
            // SEQUENTIA: no curated asset registry — list the chain's on-chain
            // issued assets instead, so the Assets page reflects real issuances.
            None => return self.list_issued_assets(start_index, limit),
            Some(db) => db.read().unwrap(),
        };
        let (total_num, results) = asset_db.list(start_index, limit, sorting);
        // Attach on-chain information alongside the registry metadata
        let results = results
            .into_iter()
            .map(|(asset_id, metadata)| {
                Ok(lookup_asset(&self, None, asset_id, Some(metadata))?
                    .chain_err(|| "missing registered asset")?)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((total_num, results))
    }

    // SEQUENTIA: enumerate every on-chain issued asset by scanning the issuance
    // index (history_db rows keyed b"i" + asset_id). Used when no registry DB is
    // configured. Sorted by asset id for stable pagination; the native/policy
    // asset is included (it is itself a genesis issuance).
    #[cfg(feature = "liquid")]
    fn list_issued_assets(
        &self,
        start_index: usize,
        limit: usize,
    ) -> Result<(usize, Vec<LiquidAsset>)> {
        let mut asset_ids: Vec<AssetId> = self
            .chain()
            .store()
            .history_db()
            .iter_scan(b"i")
            .filter_map(|row| {
                if row.key.len() == 33 && row.key[0] == b'i' {
                    AssetId::from_slice(&row.key[1..33]).ok()
                } else {
                    None
                }
            })
            .collect();
        asset_ids.sort();
        asset_ids.dedup();
        let total_num = asset_ids.len();
        let results = asset_ids
            .into_iter()
            .skip(start_index)
            .take(limit)
            .filter_map(|asset_id| self.lookup_asset(&asset_id).ok().flatten())
            .collect();
        Ok((total_num, results))
    }
}
