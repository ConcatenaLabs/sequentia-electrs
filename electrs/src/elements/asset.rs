use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use bitcoin::hashes::{sha256, sha256d, Hash};
use std::io::Write;
use elements::confidential::{Asset, Value};
use elements::encode::{deserialize, serialize, Encodable};
use elements::opcodes;
use elements::script::Instruction;
use elements::secp256k1_zkp::ZERO_TWEAK;
use elements::{issuance::ContractHash, AssetId, AssetIssuance, OutPoint, Transaction, TxIn};

use crate::chain::{BNetwork, BlockHash, Network, Txid};
use crate::elements::peg::{get_pegin_data, get_pegout_data, PeginInfo, PegoutInfo};
use crate::elements::registry::{AssetMeta, AssetRegistry};
use crate::errors::*;
use crate::new_index::schema::{TxHistoryInfo, TxHistoryKey, TxHistoryRow};
use crate::new_index::{db::DBFlush, ChainQuery, DBRow, Mempool, Query};
use crate::util::{bincode, full_hash, BlockId, Bytes, FullHash, TransactionStatus, TxInput};

lazy_static! {
    pub static ref NATIVE_ASSET_ID: AssetId =
        "6f0279e9ed041c3d710a9f57d0c02928416460c4b722ae3457a11eec381c526d"
            .parse()
            .unwrap();
    pub static ref NATIVE_ASSET_ID_TESTNET: AssetId =
        "144c654344aa716d6f3abcc1ca90e5641e4e2a7f633bc09fe3baf64585819a49"
            .parse()
            .unwrap();
    pub static ref NATIVE_ASSET_ID_REGTEST: AssetId =
        "5ac9f65c0efcc4775e0baec4ec03abdde22473cd3cf33c0419ca290e0751b225"
            .parse()
            .unwrap();
    // SEQUENTIA chain=test policy asset (elements-cli dumpassetlabels -> "bitcoin").
    pub static ref NATIVE_ASSET_ID_SEQUENTIA_TESTNET: AssetId =
        "c8eccacf0953e1931cd31e434d8319101cc36e6c38b0e2104d8687552fae3e40"
            .parse()
            .unwrap();
}

fn parse_asset_id(sl: &[u8]) -> AssetId {
    AssetId::from_slice(sl).expect("failed to parse AssetId")
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum LiquidAsset {
    Issued(IssuedAsset),
    Native(PeggedAsset),
}

#[derive(Serialize)]
pub struct PeggedAsset {
    pub asset_id: AssetId,
    pub chain_stats: PeggedAssetStats,
    pub mempool_stats: PeggedAssetStats,
}

#[derive(Serialize)]
pub struct IssuedAsset {
    pub asset_id: AssetId,
    pub issuance_txin: TxInput,
    #[serde(serialize_with = "crate::util::serialize_outpoint")]
    pub issuance_prevout: OutPoint,
    pub reissuance_token: AssetId,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<ContractHash>,

    // the confirmation status of the initial issuance transaction
    pub status: TransactionStatus,

    pub chain_stats: IssuedAssetStats,
    pub mempool_stats: IssuedAssetStats,

    // optional metadata from registry
    #[serde(flatten)]
    pub meta: Option<AssetMeta>,
}

// DB representation (issued assets only)
#[derive(Serialize, Deserialize, Debug)]
pub struct AssetRow {
    pub issuance_txid: FullHash,
    pub issuance_vin: u32,
    pub prev_txid: FullHash,
    pub prev_vout: u32,
    pub issuance: Bytes, // bincode does not like dealing with AssetIssuance, deserialization fails with "invalid type: sequence, expected a struct"
    pub reissuance_token: FullHash,
}

impl IssuedAsset {
    pub fn new(
        asset_id: &AssetId,
        asset: &AssetRow,
        (chain_stats, mempool_stats): (IssuedAssetStats, IssuedAssetStats),
        meta: Option<AssetMeta>,
        status: TransactionStatus,
    ) -> Self {
        let issuance: AssetIssuance =
            deserialize(&asset.issuance).expect("failed parsing AssetIssuance");

        let reissuance_token = parse_asset_id(&asset.reissuance_token);

        let contract_hash = if issuance.asset_entropy != [0u8; 32] {
            Some(ContractHash::from_byte_array(issuance.asset_entropy))
        } else {
            None
        };

        Self {
            asset_id: *asset_id,
            issuance_txin: TxInput {
                txid: deserialize(&asset.issuance_txid).unwrap(),
                vin: asset.issuance_vin,
            },
            issuance_prevout: OutPoint {
                txid: deserialize(&asset.prev_txid).unwrap(),
                vout: asset.prev_vout,
            },
            contract_hash,
            reissuance_token,
            status,
            chain_stats,
            mempool_stats,
            meta,
        }
    }
}

impl LiquidAsset {
    pub fn supply(&self) -> Option<u64> {
        match self {
            LiquidAsset::Native(asset) => Some(
                asset.chain_stats.peg_in_amount
                    - asset.chain_stats.peg_out_amount
                    - asset.chain_stats.burned_amount
                    + asset.mempool_stats.peg_in_amount
                    - asset.mempool_stats.peg_out_amount
                    - asset.mempool_stats.burned_amount,
            ),
            LiquidAsset::Issued(asset) => {
                if asset.chain_stats.has_blinded_issuances
                    || asset.mempool_stats.has_blinded_issuances
                {
                    None
                } else {
                    Some(
                        asset.chain_stats.issued_amount - asset.chain_stats.burned_amount
                            + asset.mempool_stats.issued_amount
                            - asset.mempool_stats.burned_amount,
                    )
                }
            }
        }
    }
    pub fn precision(&self) -> u8 {
        match self {
            LiquidAsset::Native(_) => 8,
            LiquidAsset::Issued(asset) => asset.meta.as_ref().map_or(0, |m| m.precision),
        }
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct IssuingInfo {
    pub txid: FullHash,
    pub vin: u32,
    pub is_reissuance: bool,
    // None for blinded issuances
    pub issued_amount: Option<u64>,
    pub token_amount: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct BurningInfo {
    pub txid: FullHash,
    pub vout: u32,
    pub value: u64,
}

// Index confirmed transaction issuances and save as db rows
pub fn index_confirmed_tx_assets(
    tx: &Transaction,
    confirmed_height: u32,
    network: Network,
    parent_network: BNetwork,
    supervised_assets_height: u32,
    rows: &mut Vec<DBRow>,
) {
    let supervision_in_force = supervision_active(supervised_assets_height, confirmed_height);
    let (history, issuances) =
        index_tx_assets(tx, network, parent_network, supervision_in_force);

    rows.extend(
        history.into_iter().map(|(asset_id, info)| {
            asset_history_row(&asset_id, confirmed_height, info).into_row()
        }),
    );

    // the initial issuance is kept twice: once in the history index under I<asset><height><txid:vin>,
    // and once separately under i<asset> for asset lookup with some more associated metadata.
    // reissuances are only kept under the history index.
    rows.extend(issuances.into_iter().map(|(asset_id, asset_row)| DBRow {
        key: [b"i", &asset_id.into_inner()[..]].concat(),
        value: bincode::serialize_little(&asset_row).unwrap(),
    }));
}

// Index mempool transaction issuances and save to in-memory store
pub fn index_mempool_tx_assets(
    tx: &Transaction,
    network: Network,
    parent_network: BNetwork,
    supervision_in_force: bool,
    asset_history: &mut HashMap<AssetId, Vec<TxHistoryInfo>>,
    asset_issuance: &mut HashMap<AssetId, AssetRow>,
) {
    let (history, issuances) =
        index_tx_assets(tx, network, parent_network, supervision_in_force);
    for (asset_id, info) in history {
        asset_history
            .entry(asset_id)
            .or_insert_with(Vec::new)
            .push(info);
    }
    for (asset_id, issuance) in issuances {
        asset_issuance.insert(asset_id, issuance);
    }
}

// Remove mempool transaction issuances from in-memory store
pub fn remove_mempool_tx_assets(
    to_remove: &HashSet<&Txid>,
    asset_history: &mut HashMap<AssetId, Vec<TxHistoryInfo>>,
    asset_issuance: &mut HashMap<AssetId, AssetRow>,
) {
    // TODO optimize
    asset_history.retain(|_assethash, entries| {
        entries.retain(|entry| !to_remove.contains(&entry.get_txid()));
        !entries.is_empty()
    });

    asset_issuance.retain(|_assethash, issuance| {
        let txid: Txid = deserialize(&issuance.issuance_txid).unwrap();
        !to_remove.contains(&txid)
    });
}

// Internal utility function, index a transaction and return its history entries and issuances
fn index_tx_assets(
    tx: &Transaction,
    network: Network,
    parent_network: BNetwork,
    supervision_in_force: bool,
) -> (Vec<(AssetId, TxHistoryInfo)>, Vec<(AssetId, AssetRow)>) {
    let mut history = vec![];
    let mut issuances = vec![];

    let txid = full_hash(&tx.txid()[..]);

    for (txo_index, txo) in tx.output.iter().enumerate() {
        if let Some(pegout) = get_pegout_data(txo, network, parent_network) {
            history.push((
                pegout.asset.explicit().unwrap(),
                TxHistoryInfo::Pegout(PegoutInfo {
                    txid,
                    vout: txo_index as u32,
                    value: pegout.value,
                }),
            ));
        } else if txo.script_pubkey.is_provably_unspendable() && !txo.is_fee() {
            if let (Asset::Explicit(asset_id), Value::Explicit(value)) = (txo.asset, txo.value) {
                if value > 0 {
                    history.push((
                        asset_id,
                        TxHistoryInfo::Burning(BurningInfo {
                            txid,
                            vout: txo_index as u32,
                            value: value,
                        }),
                    ));
                }
            }
        }
    }

    for (txi_index, txi) in tx.input.iter().enumerate() {
        if let Some(pegin) = get_pegin_data(txi, network) {
            history.push((
                pegin.asset,
                TxHistoryInfo::Pegin(PeginInfo {
                    txid,
                    vin: txi_index as u32,
                    value: pegin.value,
                }),
            ));
        } else if txi.has_issuance() {
            let is_reissuance = txi.asset_issuance.asset_blinding_nonce != ZERO_TWEAK;

            let asset_entropy =
                get_issuance_entropy_in_tx(txi, &tx.output, supervision_in_force)
                    .expect("invalid issuance");
            let asset_id = AssetId::from_entropy(asset_entropy);

            let issued_amount = match txi.asset_issuance.amount {
                Value::Explicit(amount) => Some(amount),
                Value::Null => Some(0),
                _ => None,
            };
            let token_amount = match txi.asset_issuance.inflation_keys {
                Value::Explicit(amount) => Some(amount),
                Value::Null => Some(0),
                _ => None,
            };

            history.push((
                asset_id,
                TxHistoryInfo::Issuing(IssuingInfo {
                    txid,
                    vin: txi_index as u32,
                    is_reissuance,
                    issued_amount,
                    token_amount,
                }),
            ));

            if !is_reissuance {
                let is_confidential = match txi.asset_issuance.inflation_keys {
                    Value::Confidential(..) => true,
                    _ => false,
                };
                let reissuance_token =
                    AssetId::reissuance_token_from_entropy(asset_entropy, is_confidential);

                issuances.push((
                    asset_id,
                    AssetRow {
                        issuance_txid: txid,
                        issuance_vin: txi_index as u32,
                        prev_txid: full_hash(&txi.previous_output.txid[..]),
                        prev_vout: txi.previous_output.vout,
                        issuance: serialize(&txi.asset_issuance),
                        reissuance_token: full_hash(&reissuance_token.into_inner()[..]),
                    },
                ));
            }
        }
    }

    (history, issuances)
}

fn asset_history_row(
    asset_id: &AssetId,
    confirmed_height: u32,
    txinfo: TxHistoryInfo,
) -> TxHistoryRow {
    let key = TxHistoryKey {
        code: b'I',
        hash: full_hash(&asset_id.into_inner()[..]),
        confirmed_height,
        txinfo,
    };
    TxHistoryRow { key }
}

pub fn lookup_asset(
    query: &Query,
    registry: Option<&Arc<RwLock<AssetRegistry>>>,
    asset_id: &AssetId,
    meta: Option<&AssetMeta>, // may optionally be provided if already known
) -> Result<Option<LiquidAsset>> {
    if query.network().pegged_asset() == Some(asset_id) {
        let (chain_stats, mempool_stats) = pegged_asset_stats(query, asset_id);

        return Ok(Some(LiquidAsset::Native(PeggedAsset {
            asset_id: *asset_id,
            chain_stats: chain_stats,
            mempool_stats: mempool_stats,
        })));
    }

    let history_db = query.chain().store().history_db();
    let mempool = query.mempool();
    let mempool_issuances = &mempool.asset_issuance;

    let chain_row = history_db
        .get(&[b"i", &asset_id.into_inner()[..]].concat())
        .map(|row| bincode::deserialize_little::<AssetRow>(&row).expect("failed parsing AssetRow"));

    let row = chain_row
        .as_ref()
        .or_else(|| mempool_issuances.get(asset_id));

    Ok(if let Some(row) = row {
        let reissuance_token = parse_asset_id(&row.reissuance_token);

        let meta = meta
            .cloned()
            .or_else(|| registry.and_then(|r| r.read().unwrap().get(asset_id).cloned()));
        let stats = issued_asset_stats(query.chain(), &mempool, asset_id, &reissuance_token);
        let status = query.get_tx_status(&deserialize(&row.issuance_txid).unwrap());

        let asset = IssuedAsset::new(asset_id, row, stats, meta, status);

        Some(LiquidAsset::Issued(asset))
    } else {
        None
    })
}

/// SEQUENTIA: the supervision declaration an issuance may carry.
///
/// A supervised asset is one whose issuer can freeze holders by consensus rule.
/// Its freeze terms are committed INTO the asset id as a third merkle leaf, so
/// deriving such an asset with the ordinary two-leaf formula yields an id that
/// does not exist: the indexer files the issuance under a phantom asset and
/// answers "asset not found" for the real one, which is what the explorer and
/// the registry then report.
///
/// Script shape, from BuildSupervisionScript in the node
/// (Sequentia src/supervision.cpp):
///
///   <"SEQSUP"> OP_DROP <asset:32> OP_DROP <descriptor:67> OP_DROP OP_RETURN
///
/// Note the trailing OP_RETURN: the output is unspendable in execution but is
/// deliberately NOT prunable, because the node rebuilds its supervised-asset set
/// from the UTXO set.
const SUPERVISION_MARKER: &[u8; 6] = b"SEQSUP";
const SUPERVISION_DESCRIPTOR_LEN: usize = 67;

/// Whether supervised asset id derivation is active at `height`.
/// Mirrors `SupervisionActive(height)` in Sequentia `src/supervision.h`:
/// activation height 0 disables the rule; a positive height activates from that height onward.
pub fn supervision_active(activation_height: u32, height: u32) -> bool {
    activation_height > 0 && height >= activation_height
}

/// Parse a supervision declaration output, accepting any valid script push form
/// (direct push, OP_PUSHDATA1, OP_PUSHDATA2, OP_PUSHDATA4), matching
/// `ParseSupervisionScript` in Sequentia `src/supervision.cpp`.
fn parse_supervision_declaration(script: &elements::Script) -> Option<(AssetId, Vec<u8>)> {
    let mut iter = script.instructions();
    match iter.next()? {
        Ok(Instruction::PushBytes(b)) if b == SUPERVISION_MARKER => {}
        _ => return None,
    }
    match iter.next()? {
        Ok(Instruction::Op(opcodes::all::OP_DROP)) => {}
        _ => return None,
    }
    let asset = match iter.next()? {
        Ok(Instruction::PushBytes(b)) if b.len() == 32 => {
            if b.iter().all(|&byte| byte == 0) {
                return None;
            }
            AssetId::from_slice(b).ok()?
        }
        _ => return None,
    };
    match iter.next()? {
        Ok(Instruction::Op(opcodes::all::OP_DROP)) => {}
        _ => return None,
    }
    let descriptor = match iter.next()? {
        Ok(Instruction::PushBytes(b)) if b.len() == SUPERVISION_DESCRIPTOR_LEN => b.to_vec(),
        _ => return None,
    };
    match iter.next()? {
        Ok(Instruction::Op(opcodes::all::OP_DROP)) => {}
        _ => return None,
    }
    match iter.next()? {
        Ok(Instruction::Op(opcodes::all::OP_RETURN)) => {}
        _ => return None,
    }
    if iter.next().is_some() {
        return None;
    }
    Some((asset, descriptor))
}

/// Entropy for a SUPERVISED issuance: E = FastMerkleRoot(H(I), H(C), H(D)).
///
/// The descriptor hash is a double SHA256 over the 67 canonical bytes, matching
/// SerializeHash in the node, and unlike the contract hash which is a single one.
fn supervised_asset_entropy(
    prevout: elements::OutPoint,
    contract_hash: ContractHash,
    descriptor: &[u8],
) -> sha256::Midstate {
    let prevout_hash = {
        let mut enc = sha256d::Hash::engine();
        prevout.consensus_encode(&mut enc).unwrap();
        sha256d::Hash::from_engine(enc)
    };
    let descriptor_hash = {
        let mut enc = sha256d::Hash::engine();
        enc.write_all(descriptor).unwrap();
        sha256d::Hash::from_engine(enc)
    };
    elements::fast_merkle_root(&[
        prevout_hash.to_byte_array(),
        contract_hash.to_byte_array(),
        descriptor_hash.to_byte_array(),
    ])
}

/// As above, but able to see the transaction's outputs.
///
/// A supervised issuance carries its declaration in an output of its OWN
/// transaction, so the derivation is only recoverable with the outputs in hand.
/// The declaration names the asset it belongs to, and the supervised derivation
/// is adopted only when supervision is active at the transaction's height and
/// it reproduces that asset, so a pre-activation transaction or one carrying
/// somebody else's declaration cannot mislabel an ordinary issuance.
pub fn get_issuance_entropy_in_tx(
    txin: &TxIn,
    outputs: &[elements::TxOut],
    supervision_in_force: bool,
) -> Result<sha256::Midstate> {
    if !txin.has_issuance() {
        bail!("input has no issuance");
    }

    let is_reissuance = txin.asset_issuance.asset_blinding_nonce != ZERO_TWEAK;

    Ok(if !is_reissuance {
        let contract_hash = ContractHash::from_slice(&txin.asset_issuance.asset_entropy)
            .chain_err(|| "invalid entropy (contract hash)")?;
        let plain = AssetId::generate_asset_entropy(txin.previous_output, contract_hash);
        if !supervision_in_force {
            return Ok(plain);
        }
        let mut chosen = plain;
        for out in outputs {
            if let Some((declared, descriptor)) = parse_supervision_declaration(&out.script_pubkey) {
                let supervised =
                    supervised_asset_entropy(txin.previous_output, contract_hash, &descriptor);
                if AssetId::from_entropy(supervised) == declared {
                    chosen = supervised;
                    break;
                }
            }
        }
        chosen
    } else {
        sha256::Midstate::from_slice(&txin.asset_issuance.asset_entropy)
            .chain_err(|| "invalid entropy (reissuance)")?
    })
}

//
// Asset stats
//

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct IssuedAssetStats {
    pub tx_count: usize,
    pub issuance_count: usize,
    pub issued_amount: u64,
    pub burned_amount: u64,
    pub has_blinded_issuances: bool,
    pub reissuance_tokens: Option<u64>, // none if confidential
    pub burned_reissuance_tokens: u64,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct PeggedAssetStats {
    pub tx_count: usize,
    pub peg_in_count: usize,
    pub peg_in_amount: u64,
    pub peg_out_count: usize,
    pub peg_out_amount: u64,
    pub burn_count: usize,
    pub burned_amount: u64,
}

type AssetStatApplyFn<T> = fn(&TxHistoryInfo, &mut T, &mut HashSet<Txid>);

fn asset_cache_key(asset_id: &AssetId) -> Bytes {
    [b"z", &asset_id.into_inner()[..]].concat()
}

fn asset_cache_row<T>(asset_id: &AssetId, stats: &T, blockhash: &BlockHash) -> DBRow
where
    T: serde::Serialize,
{
    DBRow {
        key: asset_cache_key(asset_id),
        value: bincode::serialize_little(&(stats, blockhash)).unwrap(),
    }
}

// Get stats for the network's pegged asset
fn pegged_asset_stats(query: &Query, asset_id: &AssetId) -> (PeggedAssetStats, PeggedAssetStats) {
    (
        chain_asset_stats(query.chain(), asset_id, apply_pegged_asset_stats),
        mempool_asset_stats(&query.mempool(), asset_id, apply_pegged_asset_stats),
    )
}

// Get stats for issued assets
fn issued_asset_stats(
    chain: &ChainQuery,
    mempool: &Mempool,
    asset_id: &AssetId,
    reissuance_token: &AssetId,
) -> (IssuedAssetStats, IssuedAssetStats) {
    let afn = apply_issued_asset_stats;

    let mut chain_stats = chain_asset_stats(chain, asset_id, afn);
    chain_stats.burned_reissuance_tokens =
        chain_asset_stats(chain, reissuance_token, afn).burned_amount;

    let mut mempool_stats = mempool_asset_stats(&mempool, &asset_id, afn);
    mempool_stats.burned_reissuance_tokens =
        mempool_asset_stats(mempool, &reissuance_token, afn).burned_amount;

    (chain_stats, mempool_stats)
}

// Get on-chain confirmed asset stats (issued or the pegged asset)
fn chain_asset_stats<T>(chain: &ChainQuery, asset_id: &AssetId, apply_fn: AssetStatApplyFn<T>) -> T
where
    T: Default + serde::Serialize + serde::de::DeserializeOwned,
{
    // get the last known stats and the blockhash they are updated for.
    // invalidates the cache if the block was orphaned.
    let cache: Option<(T, usize)> = chain
        .store()
        .cache_db()
        .get(&asset_cache_key(asset_id))
        .map(|c| bincode::deserialize_little(&c).unwrap())
        .and_then(|(stats, blockhash)| {
            chain
                .height_by_hash(&blockhash)
                .map(|height| (stats, height))
        });

    // update stats with new transactions since
    let (newstats, lastblock) = cache.map_or_else(
        || chain_asset_stats_delta(chain, asset_id, T::default(), 0, apply_fn),
        |(oldstats, blockheight)| {
            chain_asset_stats_delta(chain, asset_id, oldstats, blockheight + 1, apply_fn)
        },
    );

    // save updated stats to cache
    if let Some(lastblock) = lastblock {
        chain.store().cache_db().write_rows(
            vec![asset_cache_row(asset_id, &newstats, &lastblock)],
            DBFlush::Enable,
        );
    }

    newstats
}

// Update the asset stats with the delta of confirmed txs since start_height
fn chain_asset_stats_delta<T>(
    chain: &ChainQuery,
    asset_id: &AssetId,
    init_stats: T,
    start_height: usize,
    apply_fn: AssetStatApplyFn<T>,
) -> (T, Option<BlockHash>) {
    let headers = chain.store().headers();
    let history_iter = chain
        .history_iter_scan(b'I', &asset_id.into_inner()[..], start_height)
        .map(TxHistoryRow::from_row)
        .filter_map(|history| {
            // skip over entries that point to non-existing heights (may happen while new/reorged blocks are being processed)
            let header = headers.header_by_height(history.key.confirmed_height as usize)?;
            Some((history, BlockId::from(header)))
        });

    let mut stats = init_stats;
    let mut seen_txids = HashSet::new();
    let mut lastblock = None;

    for (row, blockid) in history_iter {
        if lastblock != Some(blockid.hash) {
            seen_txids.clear();
        }
        apply_fn(&row.key.txinfo, &mut stats, &mut seen_txids);
        lastblock = Some(blockid.hash);
    }

    (stats, lastblock)
}

// Get mempool asset stats (issued or the pegged asset)
pub fn mempool_asset_stats<T>(
    mempool: &Mempool,
    asset_id: &AssetId,
    apply_fn: AssetStatApplyFn<T>,
) -> T
where
    T: Default,
{
    let mut stats = T::default();

    if let Some(history) = mempool.asset_history.get(asset_id) {
        let mut seen_txids = HashSet::new();
        for info in history {
            apply_fn(info, &mut stats, &mut seen_txids)
        }
    }

    stats
}

fn apply_issued_asset_stats(
    info: &TxHistoryInfo,
    stats: &mut IssuedAssetStats,
    seen_txids: &mut HashSet<Txid>,
) {
    if seen_txids.insert(info.get_txid()) {
        stats.tx_count += 1;
    }

    match info {
        TxHistoryInfo::Issuing(issuance) => {
            stats.issuance_count += 1;

            match issuance.issued_amount {
                Some(amount) => stats.issued_amount += amount,
                None => stats.has_blinded_issuances = true,
            }

            if !issuance.is_reissuance {
                stats.reissuance_tokens = issuance.token_amount;
            }
        }

        TxHistoryInfo::Burning(info) => {
            stats.burned_amount += info.value;
        }

        TxHistoryInfo::Funding(_) | TxHistoryInfo::Spending(_) => {
            // we don't keep funding/spending entries for assets
            unreachable!();
        }

        TxHistoryInfo::Pegin(_) | TxHistoryInfo::Pegout(_) => {
            // issued assets cannot have pegins/pegouts
            unreachable!();
        }
    }
}

fn apply_pegged_asset_stats(
    info: &TxHistoryInfo,
    stats: &mut PeggedAssetStats,
    seen_txids: &mut HashSet<Txid>,
) {
    if seen_txids.insert(info.get_txid()) {
        stats.tx_count += 1;
    }

    match info {
        TxHistoryInfo::Pegin(info) => {
            stats.peg_in_count += 1;
            stats.peg_in_amount += info.value;
        }
        TxHistoryInfo::Pegout(info) => {
            stats.peg_out_count += 1;
            stats.peg_out_amount += info.value;
        }
        TxHistoryInfo::Burning(info) => {
            stats.burn_count += 1;
            stats.burned_amount += info.value;
        }
        TxHistoryInfo::Issuing(_) => {
            warn!("encountered issuance of native asset, ignoring (possibly freeinitialcoins?)");
        }
        TxHistoryInfo::Funding(_) | TxHistoryInfo::Spending(_) => {
            // these history entries variants are never kept for native assets
            unreachable!();
        }
    }
}

#[cfg(test)]
mod supervision_tests {
    use super::*;
    use crate::elements::IssuanceValue;
    use bitcoin::hex::FromHex;
    use std::convert::TryInto;

    fn unhex(s: &str) -> Vec<u8> {
        Vec::<u8>::from_hex(s).unwrap()
    }

    // A vector produced by the node itself, from a supervised issuance of the
    // shape a bridge uses (zero supply, one reissuance token, pause enabled).
    // Pinned rather than synthesised, because the failure it guards against is
    // silent: without the third leaf the indexer files the issuance under an id
    // that does not exist and answers "asset not found" for the real one, which
    // is what the explorer and the registry then report.
    //
    // A caution this cost an hour: the RPC prints `assetEntropy` for an initial
    // issuance as the COMPUTED ENTROPY, not the contract hash it commits (see
    // core_write.cpp). The contract hash here is zero, which is what the
    // issuance actually committed.
    const PREVOUT_TXID: &str = "a880955bd7d12d27b5bcc08cb2311ebb54fe9c2220d5063d884a5a9a8201b5a3";
    const PREVOUT_VOUT: u32 = 0;
    const ENTROPY: &str = "a421115d5271b0e801f66251c26d0a06792028cc4ac5cee6413a08cbfca30813";
    const REAL_ASSET: &str = "4e66ab9e583c2be736a660e50698a080bcc7d9686dc5867eb3b1ec3043cc229c";
    const REAL_TOKEN: &str = "e961295917dd8d51ea1088b35d31aeeda30871bb6b3f6ce97c639968466921fe";
    const PLAIN_ENTROPY: &str = "ecfa2912292cea43735d35e9fc4903a3fda4fa725d03a851efca24ec0e8f6d75";
    const PLAIN_ASSET: &str = "0c25f5b920d5b8979e87b7d80f333b9e8295d5a369712e3c5836ee0fcfe6393a";
    const PLAIN_TOKEN: &str = "69b078fb44309a544e819750160a098b9a501ef2f9f3b8503d50eb2525f6d3b5";
    const DECLARATION_SPK: &str = "0653455153555075209c22cc4330ecb1b37e86c56d68d9c7bc80a09806e560a636e72b3c589eab664e7543010200798e203fd6088dc3fc1155b2a1c4eefa8757af9ea60e1140a7ea3ecc0b64507a6a5a15001e0532b7fcb5b8dc37163b316bd5ab545a2f0ae83a7b796f861c38f2756a";

    // Second golden vector with a non-zero contract hash (SHA256("sequentia-supervised-test-contract"))
    // and the same prevout and descriptor.
    const NONZERO_CONTRACT_HASH: &str =
        "f978e69c5d901e07bbd2e282409179060c5c0a8d46a6aadc2d9646d246bb33c0";
    const NONZERO_SUPERVISED_ENTROPY: &str =
        "c2e5954909a23c50a8c8bdd351196cb617970a03fde9244984b525c549f7a4a5";
    const NONZERO_SUPERVISED_ASSET: &str =
        "605038ab1abd1bc5a293ad77cbd35e7e8d79d0f5b82ba024327d1c75bcb1cd6e";
    const NONZERO_SUPERVISED_TOKEN: &str =
        "e97f712a07431747c6570d09dd4c8ba466d51c1120aa38e5c77206a9e439c6fc";
    const NONZERO_PLAIN_ENTROPY: &str =
        "f268839b490ccdc528c2ccfd3aa25d386be8eb8574a884eed06119b26a6e705a";
    const NONZERO_PLAIN_ASSET: &str =
        "af5a017b1775bb359c17d0db5f0d283d6091c0fa3142e6ed40e51615ed53d048";

    #[derive(Clone, Copy)]
    enum PushForm {
        Direct,
        PushData1,
        PushData2,
        PushData4,
    }

    fn push_bytes_with(buf: &mut Vec<u8>, data: &[u8], form: PushForm) {
        match form {
            PushForm::Direct => {
                assert!(data.len() <= 75);
                buf.push(data.len() as u8);
            }
            PushForm::PushData1 => {
                buf.push(opcodes::all::OP_PUSHDATA1.into_u8());
                buf.push(data.len() as u8);
            }
            PushForm::PushData2 => {
                buf.push(opcodes::all::OP_PUSHDATA2.into_u8());
                buf.extend_from_slice(&(data.len() as u16).to_le_bytes());
            }
            PushForm::PushData4 => {
                buf.push(opcodes::all::OP_PUSHDATA4.into_u8());
                buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            }
        }
        buf.extend_from_slice(data);
    }

    fn build_declaration_script(
        asset: &AssetId,
        descriptor: &[u8],
        marker_form: PushForm,
        asset_form: PushForm,
        descriptor_form: PushForm,
    ) -> elements::Script {
        let mut raw = Vec::new();
        push_bytes_with(&mut raw, SUPERVISION_MARKER, marker_form);
        raw.push(opcodes::all::OP_DROP.into_u8());
        push_bytes_with(&mut raw, &asset.into_inner()[..], asset_form);
        raw.push(opcodes::all::OP_DROP.into_u8());
        push_bytes_with(&mut raw, descriptor, descriptor_form);
        raw.push(opcodes::all::OP_DROP.into_u8());
        raw.push(opcodes::all::OP_RETURN.into_u8());
        elements::Script::from(raw)
    }

    fn declaration_script() -> elements::Script {
        elements::Script::from(unhex(DECLARATION_SPK))
    }

    fn sample_descriptor() -> Vec<u8> {
        parse_supervision_declaration(&declaration_script())
            .expect("golden vector parses")
            .1
    }

    fn prevout() -> elements::OutPoint {
        elements::OutPoint {
            txid: PREVOUT_TXID.parse().unwrap(),
            vout: PREVOUT_VOUT,
        }
    }

    fn contract_hash() -> ContractHash {
        ContractHash::from_slice(&[0u8; 32]).unwrap()
    }

    fn make_issuance_tx(
        contract_bytes: [u8; 32],
        declaration: Option<elements::Script>,
    ) -> Transaction {
        let mut txin = TxIn::default();
        txin.previous_output = prevout();
        txin.asset_issuance = AssetIssuance {
            asset_blinding_nonce: ZERO_TWEAK,
            asset_entropy: contract_bytes,
            amount: Value::Null,
            inflation_keys: Value::Explicit(1),
            #[cfg(feature = "sequentia")]
            denomination: 0,
        };
        let mut output = vec![];
        if let Some(script_pubkey) = declaration {
            let mut txout = elements::TxOut::default();
            txout.script_pubkey = script_pubkey;
            output.push(txout);
        }
        Transaction {
            version: 2,
            lock_time: elements::LockTime::ZERO,
            input: vec![txin],
            output,
        }
    }

    #[test]
    fn parses_a_real_declaration() {
        let (asset, descriptor) =
            parse_supervision_declaration(&declaration_script()).expect("should parse");
        assert_eq!(descriptor.len(), SUPERVISION_DESCRIPTOR_LEN);
        // The declaration names the asset it governs.
        assert_eq!(asset.to_string(), REAL_ASSET);
        // version 1, then feature bits 0x0002 (pause) little-endian.
        assert_eq!(descriptor[0], 1);
        assert_eq!(u16::from_le_bytes([descriptor[1], descriptor[2]]), 2);
    }

    #[test]
    fn parses_non_minimal_push_forms_like_the_node() {
        let (expected_asset, expected_descriptor) =
            parse_supervision_declaration(&declaration_script()).unwrap();

        let combinations = [
            (PushForm::Direct, PushForm::Direct, PushForm::Direct),
            (PushForm::PushData1, PushForm::Direct, PushForm::Direct),
            (PushForm::Direct, PushForm::PushData1, PushForm::Direct),
            (PushForm::Direct, PushForm::Direct, PushForm::PushData1),
            (PushForm::PushData1, PushForm::PushData1, PushForm::PushData1),
            (PushForm::PushData2, PushForm::PushData2, PushForm::PushData2),
            (PushForm::PushData4, PushForm::PushData4, PushForm::PushData4),
            (PushForm::PushData1, PushForm::PushData2, PushForm::PushData4),
        ];

        for (mf, af, df) in combinations {
            let script =
                build_declaration_script(&expected_asset, &expected_descriptor, mf, af, df);
            let (asset, descriptor) =
                parse_supervision_declaration(&script).expect("non-minimal push form should parse");
            assert_eq!(asset, expected_asset);
            assert_eq!(descriptor, expected_descriptor);

            // End-to-end derivation through get_issuance_entropy_in_tx yields the exact supervised asset.
            let tx = make_issuance_tx([0u8; 32], Some(script));
            let entropy = get_issuance_entropy_in_tx(&tx.input[0], &tx.output, true).unwrap();
            assert_eq!(entropy.to_string(), ENTROPY);
            assert_eq!(AssetId::from_entropy(entropy).to_string(), REAL_ASSET);
            assert_eq!(
                AssetId::reissuance_token_from_entropy(entropy, false).to_string(),
                REAL_TOKEN
            );
        }
    }

    #[test]
    fn derives_the_asset_the_chain_actually_created() {
        let (declared, descriptor) =
            parse_supervision_declaration(&declaration_script()).unwrap();
        let entropy = supervised_asset_entropy(prevout(), contract_hash(), &descriptor);
        assert_eq!(entropy.to_string(), ENTROPY);
        assert_eq!(AssetId::from_entropy(entropy).to_string(), REAL_ASSET);
        assert_eq!(AssetId::from_entropy(entropy), declared);
        assert_eq!(
            AssetId::reissuance_token_from_entropy(entropy, false).to_string(),
            REAL_TOKEN
        );
    }

    #[test]
    fn golden_unsupervised_vs_supervised_zero_and_nonzero_contract_hash() {
        // Zero contract hash: unsupervised vs supervised
        let plain0 = AssetId::generate_asset_entropy(prevout(), contract_hash());
        assert_eq!(plain0.to_string(), PLAIN_ENTROPY);
        assert_eq!(AssetId::from_entropy(plain0).to_string(), PLAIN_ASSET);
        assert_eq!(
            AssetId::reissuance_token_from_entropy(plain0, false).to_string(),
            PLAIN_TOKEN
        );
        assert_ne!(AssetId::from_entropy(plain0).to_string(), REAL_ASSET);

        // Non-zero contract hash: unsupervised vs supervised
        let ch_bytes: [u8; 32] = unhex(NONZERO_CONTRACT_HASH).try_into().unwrap();
        let ch = ContractHash::from_byte_array(ch_bytes);
        let plain1 = AssetId::generate_asset_entropy(prevout(), ch);
        assert_eq!(plain1.to_string(), NONZERO_PLAIN_ENTROPY);
        assert_eq!(AssetId::from_entropy(plain1).to_string(), NONZERO_PLAIN_ASSET);

        let descriptor = sample_descriptor();
        let sup1 = supervised_asset_entropy(prevout(), ch, &descriptor);
        assert_eq!(sup1.to_string(), NONZERO_SUPERVISED_ENTROPY);
        let sup1_asset = AssetId::from_entropy(sup1);
        assert_eq!(sup1_asset.to_string(), NONZERO_SUPERVISED_ASSET);
        assert_eq!(
            AssetId::reissuance_token_from_entropy(sup1, false).to_string(),
            NONZERO_SUPERVISED_TOKEN
        );
        assert_ne!(sup1_asset, AssetId::from_entropy(plain1));

        // Verify full tx derivation with OP_PUSHDATA1 marker on non-zero contract hash
        let script = build_declaration_script(
            &sup1_asset,
            &descriptor,
            PushForm::PushData1,
            PushForm::Direct,
            PushForm::Direct,
        );
        let tx = make_issuance_tx(ch_bytes, Some(script));
        let active_entropy = get_issuance_entropy_in_tx(&tx.input[0], &tx.output, true).unwrap();
        assert_eq!(active_entropy.to_string(), NONZERO_SUPERVISED_ENTROPY);
        assert_eq!(
            AssetId::from_entropy(active_entropy).to_string(),
            NONZERO_SUPERVISED_ASSET
        );
        let inactive_entropy = get_issuance_entropy_in_tx(&tx.input[0], &tx.output, false).unwrap();
        assert_eq!(inactive_entropy.to_string(), NONZERO_PLAIN_ENTROPY);
        assert_eq!(
            AssetId::from_entropy(inactive_entropy).to_string(),
            NONZERO_PLAIN_ASSET
        );
    }

    #[test]
    fn ordinary_scripts_are_not_declarations() {
        assert!(parse_supervision_declaration(&elements::Script::new()).is_none());
        // Right length, wrong marker.
        let mut bad = unhex(DECLARATION_SPK);
        bad[1] = b'X';
        assert!(parse_supervision_declaration(&elements::Script::from(bad)).is_none());
        // Truncated.
        let short = unhex(DECLARATION_SPK);
        assert!(parse_supervision_declaration(&elements::Script::from(
            short[..short.len() - 1].to_vec()
        ))
        .is_none());
        // Trailing bytes after OP_RETURN.
        let mut trailing = unhex(DECLARATION_SPK);
        trailing.push(opcodes::all::OP_NOP.into_u8());
        assert!(parse_supervision_declaration(&elements::Script::from(trailing)).is_none());
        // Null (all-zero) asset id is rejected just like ParseSupervisionScript.
        let null_asset = AssetId::from_slice(&[0u8; 32]).unwrap();
        let null_script = build_declaration_script(
            &null_asset,
            &sample_descriptor(),
            PushForm::Direct,
            PushForm::Direct,
            PushForm::Direct,
        );
        assert!(parse_supervision_declaration(&null_script).is_none());
        // Truncated OP_PUSHDATA1 marker push.
        let truncated_pd1 = elements::Script::from(vec![
            opcodes::all::OP_PUSHDATA1.into_u8(),
            6,
            b'S',
            b'E',
            b'Q',
        ]);
        assert!(parse_supervision_declaration(&truncated_pd1).is_none());
    }

    #[test]
    fn a_declaration_for_another_asset_is_ignored() {
        // A transaction carrying somebody else's declaration must not relabel an
        // ordinary issuance, so the supervised derivation is adopted only when it
        // reproduces the asset the declaration names.
        let mut foreign = unhex(DECLARATION_SPK);
        foreign[9] ^= 0xff; // corrupt the declared asset id
        let script = elements::Script::from(foreign);
        let (declared, descriptor) = parse_supervision_declaration(&script).unwrap();
        let entropy = supervised_asset_entropy(prevout(), contract_hash(), &descriptor);
        assert_ne!(AssetId::from_entropy(entropy), declared);

        let tx = make_issuance_tx([0u8; 32], Some(script));
        let chosen = get_issuance_entropy_in_tx(&tx.input[0], &tx.output, true).unwrap();
        assert_eq!(chosen.to_string(), PLAIN_ENTROPY);
        assert_eq!(AssetId::from_entropy(chosen).to_string(), PLAIN_ASSET);
    }

    #[test]
    fn activation_height_gates_indexing_and_decoding() {
        assert!(!supervision_active(0, 0));
        assert!(!supervision_active(0, 1));
        assert!(!supervision_active(0, 1_000_000));
        assert!(!supervision_active(94_600, 0));
        assert!(!supervision_active(94_600, 94_599));
        assert!(supervision_active(94_600, 94_600));
        assert!(supervision_active(94_600, 94_601));
        assert!(!supervision_active(1, 0));
        assert!(supervision_active(1, 1));

        // Network defaults match Sequentia chainparams.
        assert_eq!(Network::SequentiaTestnet.default_supervised_assets_height(), 94_600);
        assert_eq!(Network::Liquid.default_supervised_assets_height(), 0);
        assert_eq!(Network::LiquidTestnet.default_supervised_assets_height(), 0);
        #[cfg(feature = "sequentia")]
        assert_eq!(Network::LiquidRegtest.default_supervised_assets_height(), 1);
        #[cfg(not(feature = "sequentia"))]
        assert_eq!(Network::LiquidRegtest.default_supervised_assets_height(), 0);

        // Use OP_PUSHDATA1 for the marker to test both push-form parity and height gating together.
        let (declared, descriptor) = parse_supervision_declaration(&declaration_script()).unwrap();
        let script = build_declaration_script(
            &declared,
            &descriptor,
            PushForm::PushData1,
            PushForm::Direct,
            PushForm::Direct,
        );
        let tx = make_issuance_tx([0u8; 32], Some(script));

        // Below activation height: indexed under plain asset id and plain reissuance token.
        let mut pre_rows = vec![];
        index_confirmed_tx_assets(
            &tx,
            94_599,
            Network::SequentiaTestnet,
            BNetwork::Regtest,
            94_600,
            &mut pre_rows,
        );
        let pre_issuance_row = pre_rows
            .iter()
            .find(|r| r.key.first() == Some(&b'i'))
            .expect("issuance row present");
        let pre_asset = AssetId::from_slice(&pre_issuance_row.key[1..]).unwrap();
        let pre_row: AssetRow = bincode::deserialize_little(&pre_issuance_row.value).unwrap();
        assert_eq!(pre_asset.to_string(), PLAIN_ASSET);
        assert_eq!(parse_asset_id(&pre_row.reissuance_token).to_string(), PLAIN_TOKEN);

        // At activation height: indexed under supervised asset id and supervised reissuance token.
        let mut post_rows = vec![];
        index_confirmed_tx_assets(
            &tx,
            94_600,
            Network::SequentiaTestnet,
            BNetwork::Regtest,
            94_600,
            &mut post_rows,
        );
        let post_issuance_row = post_rows
            .iter()
            .find(|r| r.key.first() == Some(&b'i'))
            .expect("issuance row present");
        let post_asset = AssetId::from_slice(&post_issuance_row.key[1..]).unwrap();
        let post_row: AssetRow = bincode::deserialize_little(&post_issuance_row.value).unwrap();
        assert_eq!(post_asset.to_string(), REAL_ASSET);
        assert_eq!(parse_asset_id(&post_row.reissuance_token).to_string(), REAL_TOKEN);

        // REST IssuanceValue decoding agrees on both sides of the boundary.
        let pre_val = IssuanceValue::from_txin(&tx.input[0], &tx.output, false);
        assert_eq!(pre_val.asset_id.to_string(), PLAIN_ASSET);
        assert_eq!(pre_val.asset_entropy.to_string(), PLAIN_ENTROPY);

        let post_val = IssuanceValue::from_txin(&tx.input[0], &tx.output, true);
        assert_eq!(post_val.asset_id.to_string(), REAL_ASSET);
        assert_eq!(post_val.asset_entropy.to_string(), ENTROPY);

        // Reissuance quotes the supervised entropy directly and resolves identically
        // regardless of supervision_in_force.
        let mut reissue_txin = TxIn::default();
        reissue_txin.previous_output = prevout();
        let mut nonce_bytes = [0u8; 32];
        nonce_bytes[0] = 1;
        let supervised_midstate: sha256::Midstate = ENTROPY.parse().unwrap();
        reissue_txin.asset_issuance = AssetIssuance {
            asset_blinding_nonce: elements::secp256k1_zkp::Tweak::from_slice(&nonce_bytes).unwrap(),
            asset_entropy: supervised_midstate.to_byte_array(),
            amount: Value::Explicit(500),
            inflation_keys: Value::Null,
            #[cfg(feature = "sequentia")]
            denomination: 0,
        };
        for active in [false, true] {
            let e = get_issuance_entropy_in_tx(&reissue_txin, &[], active).unwrap();
            assert_eq!(e.to_string(), ENTROPY);
            assert_eq!(AssetId::from_entropy(e).to_string(), REAL_ASSET);
        }
    }
}
