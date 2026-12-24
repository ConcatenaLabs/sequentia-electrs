use arraydeque::{ArrayDeque, Wrapping};
use itertools::{Either, Itertools};

#[cfg(not(feature = "liquid"))]
use bitcoin::consensus::encode::serialize;
use electrs_macros::trace;
#[cfg(feature = "liquid")]
use elements::{encode::serialize, AssetId};

use std::collections::{BTreeSet, HashMap, HashSet};
use std::iter::FromIterator;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

#[cfg(feature = "liquid")]
use crate::chain::BNetwork;
use crate::chain::{deserialize, BlockHash, Network, OutPoint, Transaction, TxOut, Txid};
use crate::config::Config;
use crate::daemon::Daemon;
use crate::errors::*;
use crate::metrics::{GaugeVec, HistogramOpts, HistogramVec, MetricOpts, Metrics};
use crate::new_index::{
    compute_script_hash, schema::FullHash, ChainQuery, FundingInfo, GetAmountVal, ScriptStats,
    SpendingInfo, SpendingInput, TxHistoryInfo, Utxo,
};
#[cfg(feature = "liquid")]
use crate::util::fees::fees_by_asset;
use crate::util::fees::{make_fee_histogram, TxFeeInfo};
use crate::util::{
    extract_tx_prevouts, full_hash, get_prev_outpoints, has_prevout, is_spendable, Bytes,
};

#[cfg(feature = "liquid")]
use crate::elements::asset;

const RECENT_TXS_SIZE: usize = 10;
const BACKLOG_STATS_TTL: u64 = 10;

/// Where the mempool reads confirmed outputs from: the chain index.
trait ConfirmedTxos: Send + Sync {
    /// The outputs among `outpoints` that are confirmed; the others are left out.
    fn lookup_available_txos(&self, outpoints: BTreeSet<OutPoint>) -> HashMap<OutPoint, TxOut>;
    /// Current indexed tip height, or None before any block is indexed.
    #[cfg(feature = "liquid")]
    fn tip_height(&self) -> Option<u32>;
}

impl ConfirmedTxos for ChainQuery {
    fn lookup_available_txos(&self, outpoints: BTreeSet<OutPoint>) -> HashMap<OutPoint, TxOut> {
        ChainQuery::lookup_available_txos(self, outpoints)
    }

    #[cfg(feature = "liquid")]
    fn tip_height(&self) -> Option<u32> {
        ChainQuery::tip_height(self)
    }
}

/// The part of the configuration the mempool reads.
struct MempoolConfig {
    network_type: Network,
    index_unspendables: bool,
    #[cfg(feature = "liquid")]
    parent_network: BNetwork,
    #[cfg(feature = "liquid")]
    supervised_assets_height: u32,
}

impl From<&Config> for MempoolConfig {
    fn from(config: &Config) -> Self {
        MempoolConfig {
            network_type: config.network_type,
            index_unspendables: config.index_unspendables,
            #[cfg(feature = "liquid")]
            parent_network: config.parent_network,
            #[cfg(feature = "liquid")]
            supervised_assets_height: config.supervised_assets_height,
        }
    }
}

pub struct Mempool {
    chain: Arc<dyn ConfirmedTxos>,
    config: MempoolConfig,
    txstore: HashMap<Txid, Transaction>,
    feeinfo: HashMap<Txid, TxFeeInfo>,
    // Map txid -> scripthashes touched, to prune efficiently on eviction.
    tx_scripthashes: HashMap<Txid, Vec<FullHash>>,
    history: HashMap<FullHash, Vec<TxHistoryInfo>>, // ScriptHash -> {history_entries}
    edges: HashMap<OutPoint, (Txid, u32)>,          // OutPoint -> (spending_txid, spending_vin)
    recent: ArrayDeque<TxOverview, RECENT_TXS_SIZE, Wrapping>, // The N most recent txs to enter the mempool
    backlog_stats: (BacklogStats, Instant),
    backlog_stats_dirty: bool,
    broadcast_epoch: u64,

    // monitoring
    latency: HistogramVec, // mempool requests latency
    delta: HistogramVec,   // # of added/removed txs
    count: GaugeVec,       // current state of the mempool

    // elements only
    #[cfg(feature = "liquid")]
    pub asset_history: HashMap<AssetId, Vec<TxHistoryInfo>>,
    #[cfg(feature = "liquid")]
    pub asset_issuance: HashMap<AssetId, asset::AssetRow>,
}

// A simplified transaction view used for the list of most recent transactions
#[derive(Serialize)]
pub struct TxOverview {
    txid: Txid,
    fee: u64,
    vsize: u64,
    #[cfg(not(feature = "liquid"))]
    value: u64,
    #[cfg(feature = "liquid")]
    discount_vsize: u64,
    // SEQUENTIA: an any-asset chain can't be summarized by a single native value.
    // Expose the per-asset explicit output totals, whether any output is blinded,
    // and the asset the fee was actually paid in (fees may be paid in any asset,
    // not just the native one). This lets the frontend render real amounts instead
    // of a blanket "Confidential" and a native-only sat/vB fee rate.
    #[cfg(feature = "liquid")]
    out_values: Vec<AssetValue>,
    #[cfg(feature = "liquid")]
    confidential: bool,
    #[cfg(feature = "liquid")]
    fee_asset: Option<AssetId>,
}

// SEQUENTIA: a single asset's summed explicit output value within a transaction.
#[cfg(feature = "liquid")]
#[derive(Serialize)]
pub struct AssetValue {
    pub asset: AssetId,
    pub value: u64,
}

impl Mempool {
    pub fn new(chain: Arc<ChainQuery>, metrics: &Metrics, config: Arc<Config>) -> Self {
        Self::with_chain(chain, metrics, MempoolConfig::from(&*config))
    }

    fn with_chain(
        chain: Arc<dyn ConfirmedTxos>,
        metrics: &Metrics,
        config: MempoolConfig,
    ) -> Self {
        Mempool {
            chain,
            config,
            txstore: HashMap::new(),
            feeinfo: HashMap::new(),
            tx_scripthashes: HashMap::new(),
            history: HashMap::new(),
            edges: HashMap::new(),
            recent: ArrayDeque::new(),
            backlog_stats: (
                BacklogStats::default(),
                Instant::now() - Duration::from_secs(BACKLOG_STATS_TTL),
            ),
            backlog_stats_dirty: false,
            broadcast_epoch: 0,
            latency: metrics.histogram_vec(
                HistogramOpts::new("mempool_latency", "Mempool requests latency (in seconds)"),
                &["part"],
            ),
            delta: metrics.histogram_vec(
                HistogramOpts::new("mempool_delta", "# of transactions added/removed"),
                &["type"],
            ),
            count: metrics.gauge_vec(
                MetricOpts::new("mempool_count", "# of elements currently at the mempool"),
                &["type"],
            ),

            #[cfg(feature = "liquid")]
            asset_history: HashMap::new(),
            #[cfg(feature = "liquid")]
            asset_issuance: HashMap::new(),
        }
    }

    pub fn network(&self) -> Network {
        self.config.network_type
    }

    pub fn lookup_txn(&self, txid: &Txid) -> Option<Transaction> {
        self.txstore.get(txid).cloned()
    }

    pub fn lookup_raw_txn(&self, txid: &Txid) -> Option<Bytes> {
        self.txstore.get(txid).map(serialize)
    }

    #[trace]
    pub fn lookup_spend(&self, outpoint: &OutPoint) -> Option<SpendingInput> {
        self.edges.get(outpoint).map(|(txid, vin)| SpendingInput {
            txid: *txid,
            vin: *vin,
            confirmed: None,
        })
    }

    pub fn has_spend(&self, outpoint: &OutPoint) -> bool {
        self.edges.contains_key(outpoint)
    }

    pub fn get_tx_fee(&self, txid: &Txid) -> Option<u64> {
        Some(self.feeinfo.get(txid)?.fee)
    }

    #[trace]
    pub fn has_unconfirmed_parents(&self, txid: &Txid) -> bool {
        let tx = match self.txstore.get(txid) {
            Some(tx) => tx,
            None => return false,
        };
        tx.input
            .iter()
            .any(|txin| self.txstore.contains_key(&txin.previous_output.txid))
    }

    #[trace]
    pub fn history(&self, scripthash: &[u8], limit: usize) -> Vec<Transaction> {
        let _timer = self.latency.with_label_values(&["history"]).start_timer();
        self.history
            .get(scripthash)
            .map_or_else(|| vec![], |entries| self._history(entries, limit))
    }

    #[trace]
    fn _history(&self, entries: &[TxHistoryInfo], limit: usize) -> Vec<Transaction> {
        entries
            .iter()
            .map(|e| e.get_txid())
            .unique()
            .take(limit)
            .map(|txid| self.txstore.get(&txid).expect("missing mempool tx"))
            .cloned()
            .collect()
    }

    #[trace]
    pub fn history_txids(&self, scripthash: &[u8], limit: usize) -> Vec<Txid> {
        let _timer = self
            .latency
            .with_label_values(&["history_txids"])
            .start_timer();
        match self.history.get(scripthash) {
            None => vec![],
            Some(entries) => entries
                .iter()
                .map(|e| e.get_txid())
                .unique()
                .take(limit)
                .collect(),
        }
    }

    #[trace]
    pub fn utxo(&self, scripthash: &[u8]) -> Vec<Utxo> {
        let _timer = self.latency.with_label_values(&["utxo"]).start_timer();
        let entries = match self.history.get(scripthash) {
            None => return vec![],
            Some(entries) => entries,
        };

        entries
            .iter()
            .filter_map(|entry| match entry {
                TxHistoryInfo::Funding(info) => {
                    // Liquid requires some additional information from the txo that's not available in the TxHistoryInfo index.
                    #[cfg(feature = "liquid")]
                    let txo = self
                        .lookup_txo(&entry.get_funded_outpoint())
                        .expect("missing txo");

                    Some(Utxo {
                        txid: deserialize(&info.txid).expect("invalid txid"),
                        vout: info.vout,
                        value: info.value,
                        confirmed: None,

                        #[cfg(feature = "liquid")]
                        asset: txo.asset,
                        #[cfg(feature = "liquid")]
                        nonce: txo.nonce,
                        #[cfg(feature = "liquid")]
                        witness: txo.witness,
                    })
                }
                TxHistoryInfo::Spending(_) => None,
                #[cfg(feature = "liquid")]
                TxHistoryInfo::Issuing(_)
                | TxHistoryInfo::Burning(_)
                | TxHistoryInfo::Pegin(_)
                | TxHistoryInfo::Pegout(_) => unreachable!(),
            })
            .filter(|utxo| !self.has_spend(&OutPoint::from(utxo)))
            .collect()
    }

    #[trace]
    // @XXX avoid code duplication with ChainQuery::stats()?
    pub fn stats(&self, scripthash: &[u8]) -> ScriptStats {
        let _timer = self.latency.with_label_values(&["stats"]).start_timer();
        let mut stats = ScriptStats::default();
        let mut seen_txids = HashSet::new();

        let entries = match self.history.get(scripthash) {
            None => return stats,
            Some(entries) => entries,
        };

        for entry in entries {
            if seen_txids.insert(entry.get_txid()) {
                stats.tx_count += 1;
            }

            match entry {
                #[cfg(not(feature = "liquid"))]
                TxHistoryInfo::Funding(info) => {
                    stats.funded_txo_count += 1;
                    stats.funded_txo_sum += info.value;
                }

                #[cfg(not(feature = "liquid"))]
                TxHistoryInfo::Spending(info) => {
                    stats.spent_txo_count += 1;
                    stats.spent_txo_sum += info.value;
                }

                // Elements
                #[cfg(feature = "liquid")]
                TxHistoryInfo::Funding(_) => {
                    stats.funded_txo_count += 1;
                }
                #[cfg(feature = "liquid")]
                TxHistoryInfo::Spending(_) => {
                    stats.spent_txo_count += 1;
                }
                #[cfg(feature = "liquid")]
                TxHistoryInfo::Issuing(_)
                | TxHistoryInfo::Burning(_)
                | TxHistoryInfo::Pegin(_)
                | TxHistoryInfo::Pegout(_) => unreachable!(),
            };
        }

        stats
    }

    #[trace]
    // Get all txids in the mempool
    pub fn txids(&self) -> Vec<&Txid> {
        let _timer = self.latency.with_label_values(&["txids"]).start_timer();
        self.txstore.keys().collect()
    }

    /// Every transaction in the mempool, borrowed: for a scan that looks at
    /// each without keeping it.
    pub fn txs(&self) -> impl Iterator<Item = (&Txid, &Transaction)> {
        self.txstore.iter()
    }

    #[trace]
    // Get an overview of the most recent transactions
    pub fn recent_txs_overview(&self) -> Vec<&TxOverview> {
        // We don't bother ever deleting elements from the recent list.
        // It may contain outdated txs that are no longer in the mempool,
        // until they get pushed out by newer transactions.
        self.recent.iter().collect()
    }

    #[trace]
    pub fn backlog_stats(&self) -> &BacklogStats {
        &self.backlog_stats.0
    }

    #[trace]
    pub fn txids_set(&self) -> HashSet<Txid> {
        return HashSet::from_iter(self.txstore.keys().cloned());
    }

    #[trace]
    pub fn update_backlog_stats(&mut self) {
        let _timer = self
            .latency
            .with_label_values(&["update_backlog_stats"])
            .start_timer();
        let feeinfo: Vec<&TxFeeInfo> = self.feeinfo.values().collect();
        self.backlog_stats = (BacklogStats::from_feeinfo_slice(&feeinfo), Instant::now());
        self.backlog_stats_dirty = false;
    }

    fn needs_backlog_stats_refresh(&self) -> bool {
        self.backlog_stats_dirty
            || self.backlog_stats.1.elapsed() > Duration::from_secs(BACKLOG_STATS_TTL)
    }

    fn maybe_refresh_backlog_stats(&mut self) {
        if self.needs_backlog_stats_refresh() {
            self.update_backlog_stats();
        }
    }

    /// Index a transaction the daemon has just accepted, without waiting for
    /// the next poll. The transaction is fetched before the write lock is
    /// taken, so readers never wait on the daemon.
    #[trace]
    pub fn add_by_txid(mempool: &RwLock<Mempool>, daemon: &Daemon, txid: Txid) -> Result<()> {
        if mempool.read().unwrap().txstore.contains_key(&txid) {
            return Ok(());
        }
        let tx = daemon
            .getmempooltx(&txid)
            .chain_err(|| format!("add_by_txid cannot find {}", txid))?;
        let mut txs_map = HashMap::new();
        txs_map.insert(txid, tx);
        mempool.write().unwrap().add_from_broadcast(txs_map);
        Ok(())
    }

    fn add_from_broadcast(&mut self, txs_map: HashMap<Txid, Transaction>) {
        self.broadcast_epoch = self.broadcast_epoch.wrapping_add(1);
        self.add(txs_map);
        self.count
            .with_label_values(&["txs"])
            .set(self.txstore.len() as f64);
        if self.backlog_stats_dirty {
            self.update_backlog_stats();
        }
    }

    /// Apply a poll batch fetched while `broadcast_epoch` was `start_epoch`.
    /// If a broadcast raced with the poll, drop any fetched transaction (and
    /// its descendants in the batch) that conflicts with an already-indexed
    /// outpoint spend so the stale poll cannot evict the newer replacement.
    fn add_from_poll(&mut self, mut fetched_txs: HashMap<Txid, Transaction>, start_epoch: u64) {
        if self.broadcast_epoch != start_epoch {
            let mut stale: HashSet<Txid> = fetched_txs
                .iter()
                .filter(|(txid, tx)| {
                    tx.input.iter().any(|txin| {
                        matches!(
                            self.edges.get(&txin.previous_output),
                            Some((spender, _)) if spender != *txid
                        )
                    })
                })
                .map(|(txid, _)| *txid)
                .collect();
            if !stale.is_empty() {
                loop {
                    let before = stale.len();
                    for (txid, tx) in &fetched_txs {
                        if stale.contains(txid) {
                            continue;
                        }
                        if tx
                            .input
                            .iter()
                            .any(|txin| stale.contains(&txin.previous_output.txid))
                        {
                            stale.insert(*txid);
                        }
                    }
                    if stale.len() == before {
                        break;
                    }
                }
                debug!(
                    "skipping {} stale poll mempool transactions conflicting with a concurrent broadcast",
                    stale.len()
                );
                fetched_txs.retain(|txid, _| !stale.contains(txid));
            }
        }
        if !fetched_txs.is_empty() {
            self.add(fetched_txs);
        }
    }

    /// Index transactions the daemon holds in its mempool. One that spends an
    /// output that is nowhere to be found is left out, with those of the batch
    /// that spend from it; the rest are indexed.
    #[trace]
    fn add(&mut self, mut txs_map: HashMap<Txid, Transaction>) {
        self.delta
            .with_label_values(&["add"])
            .observe(txs_map.len() as f64);
        let _timer = self.latency.with_label_values(&["add"]).start_timer();

        // A transaction indexed since the batch was put together (by a
        // broadcast, while a poll was fetching) stays as it is: indexing it
        // again would repeat its history entries.
        txs_map.retain(|txid, _| !self.txstore.contains_key(txid));

        // Replace-By-Fee: whatever these transactions conflict with has left
        // the daemon's mempool, and goes before they are indexed, so that an
        // outpoint never has two spenders here.
        self.evict_conflicts(&txs_map);

        let spent_prevouts = get_prev_outpoints(txs_map.values());

        // Lookup spent prevouts that were funded within the same `add` batch
        let mut txos = HashMap::new();
        let remain_prevouts = spent_prevouts
            .into_iter()
            .filter(|prevout| {
                if let Some(prevtx) = txs_map.get(&prevout.txid) {
                    if let Some(out) = prevtx.output.get(prevout.vout as usize) {
                        txos.insert(prevout.clone(), out.clone());
                        // remove from the list of remaining `prevouts`
                        return false;
                    }
                }
                true
            })
            .collect();

        // Lookup remaining spent prevouts in mempool & on-chain
        txos.extend(self.lookup_available_txos(remain_prevouts));

        // A transaction whose previous output is in neither is not indexed:
        // its parent left the mempool view since the batch was fetched (it
        // was replaced), or it spends an outpoint no transaction made. If the
        // daemon still holds it, the next poll fetches it again. Failing the
        // whole batch for it would stop the mempool from being followed.
        let unresolved = unresolved_txids(&txs_map, &txos);
        if !unresolved.is_empty() {
            warn!(
                "not indexing {} mempool transactions with unknown previous outputs: {:?}",
                unresolved.len(),
                unresolved.iter().take(10).collect::<Vec<_>>()
            );
            txs_map.retain(|txid, _| !unresolved.contains(txid));
        }

        // Add to txstore and indexes
        if !txs_map.is_empty() {
            self.backlog_stats_dirty = true;
        }
        for (txid, tx) in txs_map {
            self.txstore.insert(txid, tx);
            let tx = self.txstore.get(&txid).expect("was just added");

            let prevouts = extract_tx_prevouts(&tx, &txos, true);
            let txid_bytes = full_hash(&txid[..]);
            let mut tx_scripthashes = Vec::with_capacity(tx.input.len() + tx.output.len()); // best-effort capacity hint

            // Get feeinfo for caching and recent tx overview
            let feeinfo = TxFeeInfo::new(&tx, &prevouts, self.config.network_type);

            // SEQUENTIA: summarize the tx for the recent-tx list. On the any-asset
            // chain each output is either explicit or blinded, and the fee may be
            // paid in any asset, so walk the outputs once to collect the per-asset
            // explicit output totals and the blinded flag; the fee is the first
            // fee asset's (the node relays only transactions paying in one).
            #[cfg(feature = "liquid")]
            let (out_values, confidential, fee_asset, fee_amount) = {
                let mut totals: HashMap<AssetId, u64> = HashMap::new();
                let mut confidential = false;
                // Fee outputs are always explicit in Elements.
                for txout in tx.output.iter().filter(|txout| !txout.is_fee()) {
                    match (txout.asset.explicit(), txout.value.explicit()) {
                        (Some(a), Some(v)) => {
                            let total = totals.entry(a).or_insert(0);
                            *total = total.saturating_add(v);
                        }
                        _ => confidential = true,
                    }
                }
                let mut out_values: Vec<AssetValue> = totals
                    .into_iter()
                    .map(|(asset, value)| AssetValue { asset, value })
                    .collect();
                // Largest raw value first as a stable "primary" (cross-asset value
                // isn't truly comparable without prices, but this is deterministic).
                out_values.sort_unstable_by(|a, b| b.value.cmp(&a.value));
                let (fee_asset, fee_amount) = match fees_by_asset(tx).first() {
                    Some((asset, amount)) => (Some(*asset), *amount),
                    None => (None, 0),
                };
                (out_values, confidential, fee_asset, fee_amount)
            };

            // recent is an ArrayDeque that automatically evicts the oldest elements
            self.recent.push_front(TxOverview {
                txid,
                #[cfg(not(feature = "liquid"))]
                fee: feeinfo.fee,
                #[cfg(feature = "liquid")]
                fee: fee_amount,
                vsize: feeinfo.vsize,
                #[cfg(not(feature = "liquid"))]
                value: prevouts
                    .values()
                    .map(|prevout| prevout.value.to_sat())
                    .sum(),
                #[cfg(feature = "liquid")]
                discount_vsize: tx.discount_vsize() as u64,
                #[cfg(feature = "liquid")]
                out_values,
                #[cfg(feature = "liquid")]
                confidential,
                #[cfg(feature = "liquid")]
                fee_asset,
            });

            self.feeinfo.insert(txid, feeinfo);

            // An iterator over (ScriptHash, TxHistoryInfo)
            let spending = prevouts.into_iter().map(|(input_index, prevout)| {
                let txi = tx.input.get(input_index as usize).unwrap();
                (
                    compute_script_hash(&prevout.script_pubkey),
                    TxHistoryInfo::Spending(SpendingInfo {
                        txid: txid_bytes,
                        vin: input_index,
                        prev_txid: full_hash(&txi.previous_output.txid[..]),
                        prev_vout: txi.previous_output.vout,
                        value: prevout.value.amount_value(),
                    }),
                )
            });

            let config = &self.config;

            // An iterator over (ScriptHash, TxHistoryInfo)
            let funding = tx
                .output
                .iter()
                .enumerate()
                .filter(|(_, txo)| is_spendable(txo) || config.index_unspendables)
                .map(|(index, txo)| {
                    (
                        compute_script_hash(&txo.script_pubkey),
                        TxHistoryInfo::Funding(FundingInfo {
                            txid: txid_bytes,
                            vout: index as u32,
                            value: txo.value.amount_value(),
                        }),
                    )
                });

            // Index funding/spending history entries and spend edges
            for (scripthash, entry) in funding.chain(spending) {
                tx_scripthashes.push(scripthash);
                self.history
                    .entry(scripthash)
                    .or_insert_with(Vec::new)
                    .push(entry);
            }
            tx_scripthashes.sort_unstable();
            tx_scripthashes.dedup();
            self.tx_scripthashes.insert(txid, tx_scripthashes);
            for (i, txi) in tx.input.iter().enumerate() {
                self.edges.insert(txi.previous_output, (txid, i as u32));
            }

            // Index issued assets & native asset pegins/pegouts/burns
            #[cfg(feature = "liquid")]
            {
                let next_height = self.chain.tip_height().map_or(0, |h| h.saturating_add(1));
                let supervision_in_force =
                    asset::supervision_active(self.config.supervised_assets_height, next_height);
                asset::index_mempool_tx_assets(
                    &tx,
                    self.config.network_type,
                    self.config.parent_network,
                    supervision_in_force,
                    &mut self.asset_history,
                    &mut self.asset_issuance,
                );
            }
        }
    }

    /// Evict the indexed transactions that `txs` replace: every one spending an
    /// outpoint that one of `txs` spends, with all its descendants.
    ///
    /// Two transactions of `txs` that conflict with each other are both
    /// indexed (a consistent snapshot of the daemon's mempool holds no such
    /// pair); the edge of the outpoint they share then names one of them, and
    /// `remove` leaves it alone when the other goes.
    ///
    /// Stale poll batches that raced with a concurrent broadcast are filtered
    /// in `add_from_poll` before reaching `add`, so a poll does not evict a
    /// newer broadcast replacement.
    fn evict_conflicts(&mut self, txs: &HashMap<Txid, Transaction>) {
        let mut conflicts = HashSet::new();
        for (txid, tx) in txs {
            for txin in &tx.input {
                match self.edges.get(&txin.previous_output) {
                    Some((spender, _)) if spender != txid => {
                        conflicts.insert(*spender);
                    }
                    _ => (),
                }
            }
        }
        if conflicts.is_empty() {
            return;
        }
        let evicted = self.with_descendants(conflicts);
        debug!(
            "evicting {} replaced mempool transactions: {:?}",
            evicted.len(),
            evicted.iter().take(10).collect::<Vec<_>>()
        );
        self.remove(evicted.iter().collect());
    }

    /// `txids` and every indexed transaction that spends, directly or through
    /// others, an output of one of them.
    fn with_descendants(&self, txids: HashSet<Txid>) -> HashSet<Txid> {
        let mut found = HashSet::new();
        let mut pending: Vec<Txid> = txids.into_iter().collect();
        while let Some(txid) = pending.pop() {
            if !found.insert(txid) {
                continue;
            }
            let outputs = self.txstore.get(&txid).map_or(0, |tx| tx.output.len());
            for vout in 0..outputs {
                if let Some((child, _)) = self.edges.get(&OutPoint::new(txid, vout as u32)) {
                    pending.push(*child);
                }
            }
        }
        found
    }

    fn lookup_txo(&self, outpoint: &OutPoint) -> Option<TxOut> {
        self.txstore
            .get(&outpoint.txid)
            .and_then(|tx| tx.output.get(outpoint.vout as usize).cloned())
    }

    /// The outputs `outpoints` name, from the mempool or the chain. Fails if
    /// any is missing.
    #[trace]
    pub fn lookup_txos(&self, outpoints: BTreeSet<OutPoint>) -> Result<HashMap<OutPoint, TxOut>> {
        let txos = self.lookup_available_txos(outpoints.clone());
        match outpoints.iter().find(|outpoint| !txos.contains_key(outpoint)) {
            Some(missing) => bail!("missing txo {}", missing),
            None => Ok(txos),
        }
    }

    /// The outputs among `outpoints` that the mempool or the chain holds. One
    /// that neither holds is left out: a transaction may spend an outpoint no
    /// transaction made (a consensus-special spend), and a request that names
    /// such a transaction is still answered.
    #[trace]
    pub fn lookup_available_txos(&self, outpoints: BTreeSet<OutPoint>) -> HashMap<OutPoint, TxOut> {
        let _timer = self
            .latency
            .with_label_values(&["lookup_txos"])
            .start_timer();

        // Get the txos available in the mempool, skipping over (and collecting) missing ones
        let (mut txos, remain_outpoints): (HashMap<_, _>, _) =
            outpoints
                .into_iter()
                .partition_map(|outpoint| match self.lookup_txo(&outpoint) {
                    Some(txout) => Either::Left((outpoint, txout)),
                    None => Either::Right(outpoint),
                });

        // Get the remaining txos from the chain
        txos.extend(self.chain.lookup_available_txos(remain_outpoints));

        txos
    }

    #[trace]
    fn remove(&mut self, to_remove: HashSet<&Txid>) {
        self.delta
            .with_label_values(&["remove"])
            .observe(to_remove.len() as f64);
        let _timer = self.latency.with_label_values(&["remove"]).start_timer();

        let mut removed_any = false;
        for txid in &to_remove {
            // Already gone: a replacement that came in through a broadcast
            // evicts what it conflicts with, ahead of the poll that would.
            let tx = match self.txstore.remove(*txid) {
                Some(tx) => tx,
                None => {
                    debug!("mempool tx {} was already removed", txid);
                    continue;
                }
            };
            removed_any = true;

            self.feeinfo.remove(*txid);

            match self.tx_scripthashes.remove(*txid) {
                Some(scripthashes) => prune_history_entries(&mut self.history, &scripthashes, txid),
                None => warn!("missing tx_scripthashes for mempool tx {}", txid),
            }

            // Only the edges that name this transaction are its own. An edge
            // naming another spender belongs to a transaction still indexed,
            // and removing it would leave that one's spend unrecorded.
            for txin in tx.input {
                let outpoint = txin.previous_output;
                match self.edges.get(&outpoint).map(|(spender, _)| *spender) {
                    Some(spender) if spender == **txid => {
                        self.edges.remove(&outpoint);
                    }
                    Some(spender) => warn!(
                        "mempool edge for outpoint {}:{} names {}, not the removed tx {}",
                        outpoint.txid, outpoint.vout, spender, txid
                    ),
                    None => warn!(
                        "missing mempool edge for outpoint {}:{} (tx {})",
                        outpoint.txid, outpoint.vout, txid
                    ),
                }
            }
        }

        if removed_any {
            self.backlog_stats_dirty = true;
        }

        #[cfg(feature = "liquid")]
        asset::remove_mempool_tx_assets(
            &to_remove,
            &mut self.asset_history,
            &mut self.asset_issuance,
        );
    }

    #[cfg(feature = "liquid")]
    #[trace]
    pub fn asset_history(&self, asset_id: &AssetId, limit: usize) -> Vec<Transaction> {
        let _timer = self
            .latency
            .with_label_values(&["asset_history"])
            .start_timer();
        self.asset_history
            .get(asset_id)
            .map_or_else(|| vec![], |entries| self._history(entries, limit))
    }

    /// Sync our local view of the mempool with the bitcoind Daemon RPC. If the chain tip moves before
    /// the mempool is fetched in full, syncing is aborted and an Ok(false) is returned.
    #[trace]
    pub fn update(
        mempool: &Arc<RwLock<Mempool>>,
        daemon: &Daemon,
        tip: &BlockHash,
    ) -> Result<bool> {
        let (_timer, count, start_epoch, indexed_before) = {
            let mempool = mempool.read().unwrap();
            let timer = mempool.latency.with_label_values(&["update"]).start_timer();
            (
                timer,
                mempool.count.clone(),
                mempool.broadcast_epoch,
                mempool.txids_set(),
            )
        };

        // Get bitcoind's current list of mempool txids
        let bitcoind_txids = daemon
            .getmempooltxids()
            .chain_err(|| "failed to update mempool from daemon")?;

        // Remove evicted mempool transactions from the local mempool view.
        // Diff against the pre-RPC snapshot so a transaction added concurrently
        // via `add_by_txid` during `getmempooltxids()` is never evicted by a
        // stale daemon snapshot.
        let evicted_txids = indexed_before
            .difference(&bitcoind_txids)
            .collect::<HashSet<_>>();
        if !evicted_txids.is_empty() {
            let mut mp = mempool.write().unwrap();
            mp.remove(evicted_txids);
            count
                .with_label_values(&["txs"])
                .set(mp.txstore.len() as f64);
        } // avoids acquiring a lock when there are no evictions

        // Get the current list of mempool txids in the local mempool view
        let indexed_txids = mempool.read().unwrap().txids_set();

        // Find transactions available in bitcoind's mempool but not indexed locally
        let new_txids = bitcoind_txids
            .difference(&indexed_txids)
            .collect::<Vec<_>>();

        debug!(
            "mempool with total {} txs, {} indexed locally, {} to fetch",
            bitcoind_txids.len(),
            indexed_txids.len(),
            new_txids.len()
        );
        count
            .with_label_values(&["all_txs"])
            .set(bitcoind_txids.len() as f64);
        count
            .with_label_values(&["indexed_txs"])
            .set(indexed_txids.len() as f64);
        count
            .with_label_values(&["missing_txs"])
            .set(new_txids.len() as f64);

        if new_txids.is_empty() {
            if mempool.read().unwrap().needs_backlog_stats_refresh() {
                let mut mp = mempool.write().unwrap();
                count
                    .with_label_values(&["txs"])
                    .set(mp.txstore.len() as f64);
                mp.maybe_refresh_backlog_stats();
            }
            return Ok(true);
        }

        // Fetch missing transactions from bitcoind
        let mut fetched_txs = daemon.gettransactions_available(&new_txids)?;

        // Abort if the chain tip moved while fetching transactions
        if daemon.getbestblockhash()? != *tip {
            warn!("chain tip moved while updating mempool");
            return Ok(false);
        }

        // Find which transactions were requested but are no longer available in bitcoind's mempool,
        // typically due to Replace-By-Fee (or mempool eviction for some other reason) taking place
        // between querying for the mempool txids and querying for the transactions themselves.
        let mut replaced_txids: HashSet<_> = new_txids
            .into_iter()
            .filter(|txid| !fetched_txs.contains_key(*txid))
            .cloned()
            .collect();

        if replaced_txids.is_empty() {
            trace!("fetched complete mempool snapshot");
        } else {
            warn!(
                "could not to fetch {} replaced/evicted mempool transactions: {:?}",
                replaced_txids.len(),
                replaced_txids.iter().take(10).collect::<Vec<_>>()
            );
        }

        // If we were unable to get a complete consistent snapshot of the bitcoind mempool,
        // detect and remove any transactions that spend from the missing (replaced) transactions
        // or any of their descendants. This is necessary because it could be possible to fetch the
        // child tx successfully before the parent is replaced, but miss the replaced parent tx.
        while !replaced_txids.is_empty() {
            let mut descendants_txids = HashSet::new();
            fetched_txs.retain(|txid, tx| {
                let parent_was_replaced = tx
                    .input
                    .iter()
                    .any(|txin| replaced_txids.contains(&txin.previous_output.txid));
                if parent_was_replaced {
                    descendants_txids.insert(*txid);
                }
                !parent_was_replaced
            });
            trace!(
                "detected {} replaced mempool descendants",
                descendants_txids.len()
            );
            replaced_txids = descendants_txids;
        }

        // Add fetched transactions to our view of the mempool
        trace!("indexing {} new mempool transactions", fetched_txs.len());
        if !fetched_txs.is_empty() {
            let mut mempool = mempool.write().unwrap();

            mempool.add_from_poll(fetched_txs, start_epoch);

            count
                .with_label_values(&["txs"])
                .set(mempool.txstore.len() as f64);

            // Update cached backlog stats (if dirty or expired)
            mempool.maybe_refresh_backlog_stats();
        } else if mempool.read().unwrap().needs_backlog_stats_refresh() {
            let mut mempool = mempool.write().unwrap();
            count
                .with_label_values(&["txs"])
                .set(mempool.txstore.len() as f64);
            mempool.maybe_refresh_backlog_stats();
        }

        trace!("mempool is synced");

        Ok(true)
    }
}

/// The transactions of `txs` with a previous output that `txos` does not hold,
/// and those of `txs` that spend from one of them, directly or through others.
fn unresolved_txids(
    txs: &HashMap<Txid, Transaction>,
    txos: &HashMap<OutPoint, TxOut>,
) -> HashSet<Txid> {
    let mut unresolved = HashSet::new();
    loop {
        let found = unresolved.len();
        for (txid, tx) in txs {
            if unresolved.contains(txid) {
                continue;
            }
            let unknown_prevout = tx.input.iter().filter(|txin| has_prevout(txin)).any(|txin| {
                let prevout = &txin.previous_output;
                unresolved.contains(&prevout.txid) || !txos.contains_key(prevout)
            });
            if unknown_prevout {
                unresolved.insert(*txid);
            }
        }
        // Each pass finds the next generation of descendants; in a batch
        // where every previous output is known, the first is the only one.
        if unresolved.len() == found {
            return unresolved;
        }
    }
}

fn prune_history_entries(
    history: &mut HashMap<FullHash, Vec<TxHistoryInfo>>,
    scripthashes: &[FullHash],
    txid: &Txid,
) {
    for scripthash in scripthashes {
        let entries = match history.get_mut(scripthash) {
            Some(entries) => entries,
            None => {
                warn!("missing mempool history bucket for tx {}", txid);
                continue;
            }
        };

        let before = entries.len();
        entries.retain(|entry| entry.get_txid() != *txid);
        if entries.len() == before {
            warn!("mempool tx {} not found in its history bucket", txid);
        }

        if entries.is_empty() {
            history.remove(scripthash);
        }
    }
}

#[derive(Serialize)]
pub struct BacklogStats {
    pub count: u32,
    pub vsize: u64,     // in virtual bytes (= weight/4)
    pub total_fee: u64, // in satoshis
    pub fee_histogram: Vec<(f64, u64)>,
}

impl BacklogStats {
    fn default() -> Self {
        BacklogStats {
            count: 0,
            vsize: 0,
            total_fee: 0,
            fee_histogram: vec![(0.0, 0)],
        }
    }

    #[trace]
    fn from_feeinfo_slice(fees: &[&TxFeeInfo]) -> Self {
        let (count, vsize, total_fee) =
            fees.iter().fold((0, 0, 0), |(count, vsize, fee), feeinfo| {
                (count + 1, vsize + feeinfo.vsize, fee + feeinfo.fee)
            });

        BacklogStats {
            count,
            vsize,
            total_fee,
            fee_histogram: make_fee_histogram(fees.iter().copied().collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::Script;

    /// Confirmed outputs, as the chain index would answer for them.
    struct Confirmed(HashMap<OutPoint, TxOut>);

    impl ConfirmedTxos for Confirmed {
        fn lookup_available_txos(&self, outpoints: BTreeSet<OutPoint>) -> HashMap<OutPoint, TxOut> {
            outpoints
                .into_iter()
                .filter_map(|outpoint| Some((outpoint, self.0.get(&outpoint)?.clone())))
                .collect()
        }

        #[cfg(feature = "liquid")]
        fn tip_height(&self) -> Option<u32> {
            Some(0)
        }
    }

    fn script() -> Script {
        vec![0x51].into()
    }

    #[cfg(not(feature = "liquid"))]
    fn txout(value: u64) -> TxOut {
        TxOut {
            value: bitcoin::Amount::from_sat(value),
            script_pubkey: script(),
        }
    }

    #[cfg(feature = "liquid")]
    fn txout(value: u64) -> TxOut {
        use elements::confidential::{Asset, Value};
        TxOut {
            asset: Asset::Explicit(*Network::LiquidRegtest.native_asset()),
            value: Value::Explicit(value),
            script_pubkey: script(),
            ..Default::default()
        }
    }

    /// A transaction spending `inputs` into outputs of `values`; `tag` tells
    /// apart transactions that are otherwise the same.
    #[cfg(not(feature = "liquid"))]
    fn tx(inputs: &[OutPoint], values: &[u64], tag: u32) -> (Txid, Transaction) {
        use bitcoin::{absolute::LockTime, transaction::Version, TxIn};
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::from_consensus(tag),
            input: inputs
                .iter()
                .map(|outpoint| TxIn {
                    previous_output: *outpoint,
                    ..Default::default()
                })
                .collect(),
            output: values.iter().map(|value| txout(*value)).collect(),
        };
        (tx.compute_txid(), tx)
    }

    #[cfg(feature = "liquid")]
    fn tx(inputs: &[OutPoint], values: &[u64], tag: u32) -> (Txid, Transaction) {
        use elements::{LockTime, TxIn};
        let tx = Transaction {
            version: 2,
            lock_time: LockTime::from_consensus(tag),
            input: inputs
                .iter()
                .map(|outpoint| TxIn {
                    previous_output: *outpoint,
                    ..Default::default()
                })
                .collect(),
            output: values.iter().map(|value| txout(*value)).collect(),
        };
        (tx.txid(), tx)
    }

    /// The `n`th confirmed output, worth 100 000.
    fn confirmed(n: u8) -> OutPoint {
        OutPoint::new(deserialize(&[n; 32]).unwrap(), 0)
    }

    fn mempool() -> Mempool {
        let chain = Confirmed((1..=9).map(|n| (confirmed(n), txout(100_000))).collect());
        let config = MempoolConfig {
            #[cfg(not(feature = "liquid"))]
            network_type: Network::Regtest,
            #[cfg(feature = "liquid")]
            network_type: Network::LiquidRegtest,
            index_unspendables: false,
            #[cfg(feature = "liquid")]
            parent_network: BNetwork::Regtest,
            #[cfg(feature = "liquid")]
            supervised_assets_height: Network::LiquidRegtest.default_supervised_assets_height(),
        };
        let metrics = Metrics::new("127.0.0.1:0".parse().unwrap());
        Mempool::with_chain(Arc::new(chain), &metrics, config)
    }

    fn add(mempool: &mut Mempool, txs: &[&(Txid, Transaction)]) {
        let batch = txs.iter().map(|(txid, tx)| (*txid, tx.clone())).collect();
        mempool.add(batch);
    }

    fn remove(mempool: &mut Mempool, txids: &[Txid]) {
        mempool.remove(txids.iter().collect());
    }

    fn txids(txids: &[Txid]) -> HashSet<Txid> {
        txids.iter().copied().collect()
    }

    fn spender(mempool: &Mempool, outpoint: &OutPoint) -> Option<Txid> {
        mempool.lookup_spend(outpoint).map(|spend| spend.txid)
    }

    /// Every index agrees with the transactions held: one edge per input, to
    /// its transaction, and history, fees and scripts for those alone.
    fn assert_consistent(mempool: &Mempool) {
        let held = mempool.txids_set();
        let inputs: usize = mempool.txstore.values().map(|tx| tx.input.len()).sum();
        assert_eq!(mempool.edges.len(), inputs);
        for (txid, tx) in &mempool.txstore {
            for (vin, txin) in tx.input.iter().enumerate() {
                assert_eq!(
                    mempool.edges.get(&txin.previous_output),
                    Some(&(*txid, vin as u32))
                );
            }
        }
        assert_eq!(mempool.feeinfo.keys().copied().collect::<HashSet<_>>(), held);
        assert_eq!(
            mempool.tx_scripthashes.keys().copied().collect::<HashSet<_>>(),
            held
        );
        let in_history: HashSet<Txid> = mempool
            .history
            .values()
            .flatten()
            .map(|entry| entry.get_txid())
            .collect();
        assert_eq!(in_history, held);
    }

    #[test]
    fn replacement_evicts_the_transaction_it_replaces() {
        let mut mempool = mempool();
        let coin = confirmed(1);
        let original = tx(&[coin], &[90_000], 0);
        let replacement = tx(&[coin], &[80_000], 1);

        add(&mut mempool, &[&original]);
        assert_eq!(spender(&mempool, &coin), Some(original.0));

        // The replacement is broadcast: it is indexed before the next poll.
        add(&mut mempool, &[&replacement]);
        assert_eq!(mempool.txids_set(), txids(&[replacement.0]));
        assert_eq!(spender(&mempool, &coin), Some(replacement.0));
        assert!(mempool.lookup_txn(&original.0).is_none());
        assert_eq!(
            mempool.history_txids(&compute_script_hash(&script()), 10),
            vec![replacement.0]
        );
        assert_consistent(&mempool);

        // The poll then finds the original gone from the daemon's mempool:
        // there is nothing left to remove, and the replacement keeps its spend.
        remove(&mut mempool, &[original.0]);
        assert_eq!(spender(&mempool, &coin), Some(replacement.0));
        assert_consistent(&mempool);

        // The replacement confirms.
        remove(&mut mempool, &[replacement.0]);
        assert!(mempool.txstore.is_empty() && mempool.edges.is_empty());
        assert!(mempool.history.is_empty());
        assert_consistent(&mempool);
    }

    #[test]
    fn two_replacements_between_polls() {
        let mut mempool = mempool();
        let (coin, other) = (confirmed(1), confirmed(2));
        let first = tx(&[coin], &[90_000], 0);
        let second = tx(&[coin, other], &[180_000], 1);
        let third = tx(&[coin], &[70_000], 2);

        add(&mut mempool, &[&first]);
        add(&mut mempool, &[&second]);
        assert_eq!(spender(&mempool, &other), Some(second.0));
        add(&mut mempool, &[&third]);
        assert_eq!(mempool.txids_set(), txids(&[third.0]));
        assert_eq!(spender(&mempool, &coin), Some(third.0));
        // The second replacement's other input is free again.
        assert_eq!(spender(&mempool, &other), None);
        assert_consistent(&mempool);

        // One poll finds both earlier ones gone.
        remove(&mut mempool, &[first.0, second.0]);
        assert_eq!(spender(&mempool, &coin), Some(third.0));
        assert_consistent(&mempool);

        remove(&mut mempool, &[third.0]);
        assert!(mempool.txstore.is_empty() && mempool.edges.is_empty());
        assert_consistent(&mempool);
    }

    #[test]
    fn replacement_evicts_descendants() {
        let mut mempool = mempool();
        let (coin, second_coin, unrelated_coin) = (confirmed(1), confirmed(2), confirmed(3));
        let parent = tx(&[coin], &[40_000, 40_000], 0);
        let child = tx(&[OutPoint::new(parent.0, 0)], &[30_000], 0);
        let grandchild = tx(&[OutPoint::new(child.0, 0)], &[20_000], 0);
        // Spends the parent's other output together with a confirmed one.
        let sibling = tx(&[OutPoint::new(parent.0, 1), second_coin], &[130_000], 0);
        let unrelated = tx(&[unrelated_coin], &[90_000], 0);
        let replacement = tx(&[coin], &[70_000], 1);

        // One poll indexes a parent with those that spend from it.
        add(
            &mut mempool,
            &[&parent, &child, &grandchild, &sibling, &unrelated],
        );
        assert_eq!(mempool.txstore.len(), 5);
        assert!(mempool.has_unconfirmed_parents(&grandchild.0));
        assert_consistent(&mempool);

        add(&mut mempool, &[&replacement]);
        assert_eq!(
            mempool.txids_set(),
            txids(&[replacement.0, unrelated.0])
        );
        assert_eq!(spender(&mempool, &coin), Some(replacement.0));
        assert_eq!(spender(&mempool, &second_coin), None);
        assert_eq!(spender(&mempool, &unrelated_coin), Some(unrelated.0));
        assert_eq!(spender(&mempool, &OutPoint::new(parent.0, 0)), None);
        assert_consistent(&mempool);

        // The poll's own eviction of them all changes nothing.
        remove(
            &mut mempool,
            &[parent.0, child.0, grandchild.0, sibling.0],
        );
        assert_eq!(mempool.txstore.len(), 2);
        assert_consistent(&mempool);
    }

    #[test]
    fn a_replacement_in_a_poll_batch_evicts_too() {
        let mut mempool = mempool();
        let coin = confirmed(1);
        let original = tx(&[coin], &[90_000], 0);
        let child = tx(&[OutPoint::new(original.0, 0)], &[80_000], 0);
        let replacement = tx(&[coin], &[70_000], 1);
        let follow_up = tx(&[OutPoint::new(replacement.0, 0)], &[60_000], 0);

        add(&mut mempool, &[&original, &child]);
        // The poll that missed the replacement's arrival fetches it with what
        // spends from it.
        add(&mut mempool, &[&replacement, &follow_up]);
        assert_eq!(
            mempool.txids_set(),
            txids(&[replacement.0, follow_up.0])
        );
        assert_consistent(&mempool);
    }

    #[test]
    fn indexing_a_transaction_again_changes_nothing() {
        let mut mempool = mempool();
        let original = tx(&[confirmed(1)], &[90_000], 0);
        add(&mut mempool, &[&original]);
        add(&mut mempool, &[&original]);
        let scripthash = compute_script_hash(&script());
        assert_eq!(mempool.history.get(&scripthash).map(Vec::len), Some(2));
        assert_eq!(mempool.stats(&scripthash).funded_txo_count, 1);
        assert_consistent(&mempool);
    }

    #[test]
    fn remove_leaves_an_edge_it_does_not_own() {
        let mut mempool = mempool();
        let (coin, other_coin) = (confirmed(1), confirmed(2));
        let original = tx(&[coin, other_coin], &[190_000], 0);
        let conflicting = tx(&[coin], &[80_000], 1);
        add(&mut mempool, &[&original]);

        // An edge that names another spender, and one that is missing: states
        // only an inconsistency could leave. Removing the transaction neither
        // aborts nor takes the other spender's edge.
        mempool.edges.insert(coin, (conflicting.0, 0));
        mempool.edges.remove(&other_coin);
        remove(&mut mempool, &[original.0]);
        assert!(mempool.txstore.is_empty());
        assert_eq!(spender(&mempool, &coin), Some(conflicting.0));
        assert_eq!(spender(&mempool, &other_coin), None);

        // A transaction that is not held is not an error either.
        remove(&mut mempool, &[original.0, conflicting.0]);
    }

    #[test]
    fn lookup_skips_the_outpoints_nothing_holds() {
        let mut mempool = mempool();
        let coin = confirmed(1);
        let parent = tx(&[coin], &[90_000], 0);
        add(&mut mempool, &[&parent]);
        let unconfirmed = OutPoint::new(parent.0, 0);
        // An outpoint no transaction made, as a consensus-special spend names.
        let phantom = OutPoint::new(deserialize(&[0xee; 32]).unwrap(), 7);
        let outpoints: BTreeSet<OutPoint> = vec![coin, unconfirmed, phantom].into_iter().collect();

        let txos = mempool.lookup_available_txos(outpoints.clone());
        assert_eq!(txos.len(), 2);
        assert_eq!(txos.get(&coin), Some(&txout(100_000)));
        assert_eq!(txos.get(&unconfirmed), Some(&txout(90_000)));

        // The strict lookup names it.
        let err = mempool.lookup_txos(outpoints).unwrap_err();
        assert!(err.to_string().contains("missing txo"), "{}", err);
        assert!(mempool
            .lookup_txos(vec![coin, unconfirmed].into_iter().collect())
            .is_ok());
    }

    #[test]
    fn a_transaction_with_an_unknown_prevout_is_left_out() {
        let mut mempool = mempool();
        let phantom = OutPoint::new(deserialize(&[0xee; 32]).unwrap(), 7);
        // Spends an outpoint nothing holds, and three that spend from it, in
        // one batch with two that have nothing to do with it.
        let orphan = tx(&[phantom, confirmed(1)], &[1_000, 1_000], 0);
        let child = tx(&[OutPoint::new(orphan.0, 0)], &[900], 0);
        let grandchild = tx(&[OutPoint::new(child.0, 0), confirmed(2)], &[800], 0);
        let other_child = tx(&[OutPoint::new(orphan.0, 1)], &[700], 0);
        let sound = tx(&[confirmed(3)], &[90_000], 0);
        let sound_child = tx(&[OutPoint::new(sound.0, 0)], &[80_000], 0);

        add(
            &mut mempool,
            &[&grandchild, &orphan, &sound_child, &child, &other_child, &sound],
        );
        assert_eq!(mempool.txids_set(), txids(&[sound.0, sound_child.0]));
        // Nothing of those left out stays behind: their inputs read unspent.
        assert_eq!(spender(&mempool, &confirmed(1)), None);
        assert_eq!(spender(&mempool, &confirmed(2)), None);
        assert_eq!(spender(&mempool, &confirmed(3)), Some(sound.0));
        assert_consistent(&mempool);

        // A poll's batch whose parent a broadcast has replaced meanwhile:
        // the child goes unindexed, and the replacement stays.
        let replaced = tx(&[confirmed(4)], &[90_000], 0);
        let replacement = tx(&[confirmed(4)], &[80_000], 1);
        let late_child = tx(&[OutPoint::new(replaced.0, 0)], &[70_000], 0);
        add(&mut mempool, &[&replaced]);
        add(&mut mempool, &[&replacement]);
        add(&mut mempool, &[&late_child]);
        assert_eq!(
            mempool.txids_set(),
            txids(&[sound.0, sound_child.0, replacement.0])
        );
        assert_consistent(&mempool);
    }

    #[test]
    fn stale_poll_does_not_evict_concurrent_broadcast_replacement() {
        let mut mempool = mempool();
        let (coin, unrelated_coin) = (confirmed(1), confirmed(2));
        let original = tx(&[coin], &[90_000], 0);
        let original_child = tx(&[OutPoint::new(original.0, 0)], &[80_000], 0);
        let replacement = tx(&[coin], &[70_000], 1);
        let unrelated = tx(&[unrelated_coin], &[90_000], 0);

        // Poll begins before the broadcast replacement arrives.
        let start_epoch = mempool.broadcast_epoch;

        // Meanwhile, the replacement is broadcast and indexed immediately.
        let mut broadcast_batch = HashMap::new();
        broadcast_batch.insert(replacement.0, replacement.1.clone());
        mempool.add_from_broadcast(broadcast_batch);
        assert_eq!(mempool.txids_set(), txids(&[replacement.0]));
        assert_eq!(spender(&mempool, &coin), Some(replacement.0));

        // The stale poll finishes with the replaced original, its child, and an
        // unrelated tx. The original and its child must be dropped while the
        // replacement remains intact and the unrelated tx is indexed.
        let mut stale_poll_batch = HashMap::new();
        stale_poll_batch.insert(original.0, original.1.clone());
        stale_poll_batch.insert(original_child.0, original_child.1.clone());
        stale_poll_batch.insert(unrelated.0, unrelated.1.clone());
        mempool.add_from_poll(stale_poll_batch, start_epoch);

        assert_eq!(
            mempool.txids_set(),
            txids(&[replacement.0, unrelated.0])
        );
        assert_eq!(spender(&mempool, &coin), Some(replacement.0));
        assert_eq!(spender(&mempool, &unrelated_coin), Some(unrelated.0));
        assert_consistent(&mempool);
    }

    #[test]
    fn backlog_stats_refresh_on_broadcast_rbf_and_removal_only_poll() {
        let mut mempool = mempool();
        let (coin1, coin2) = (confirmed(1), confirmed(2));
        let first = tx(&[coin1], &[90_000], 0);
        let replacement = tx(&[coin1], &[70_000], 1);
        let second = tx(&[coin2], &[85_000], 0);

        add(&mut mempool, &[&first, &second]);
        mempool.update_backlog_stats();
        assert_eq!(mempool.backlog_stats().count, 2);
        assert!(!mempool.backlog_stats_dirty);

        // Broadcast RBF updates backlog stats immediately even within TTL.
        let mut broadcast_batch = HashMap::new();
        broadcast_batch.insert(replacement.0, replacement.1.clone());
        mempool.add_from_broadcast(broadcast_batch);
        assert!(!mempool.backlog_stats_dirty);
        assert_eq!(mempool.backlog_stats().count, 2);
        #[cfg(not(feature = "liquid"))]
        assert_eq!(mempool.backlog_stats().total_fee, 30_000 + 15_000);

        // Removal-only eviction marks backlog stats dirty so the poll refreshes
        // them even when `new_txids` is empty and TTL has not expired.
        remove(&mut mempool, &[replacement.0, second.0]);
        assert!(mempool.backlog_stats_dirty);
        assert!(mempool.needs_backlog_stats_refresh());
        mempool.maybe_refresh_backlog_stats();
        assert!(!mempool.backlog_stats_dirty);
        assert_eq!(mempool.backlog_stats().count, 0);
        assert_eq!(mempool.backlog_stats().total_fee, 0);
    }
}
