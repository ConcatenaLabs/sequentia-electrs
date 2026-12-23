use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::hashes::{sha256, sha256d::Hash as Sha256dHash, Hash, HashEngine};
use bitcoin::hex::DisplayHex;
use error_chain::ChainedError;
use serde_json::{from_str, Value};

use electrs_macros::trace;

#[cfg(not(feature = "liquid"))]
use bitcoin::consensus::encode::serialize_hex;
#[cfg(feature = "liquid")]
use elements::encode::serialize_hex;
use crate::chain::Txid;
use crate::config::{Config, RpcLogging};
use crate::electrum::{get_electrum_height, ProtocolVersion};
use crate::errors::*;
use crate::metrics::{Counter, Gauge, HistogramOpts, HistogramVec, MetricOpts, Metrics};
use crate::new_index::{Query, Utxo};
use crate::util::electrum_merkle::{get_header_merkle_proof, get_id_from_pos, get_tx_merkle_proof};
use crate::util::{
    create_socket, spawn_thread, try_spawn_thread, BlockId, BoolThen, Channel, FullHash,
    HeaderEntry,
};

const ELECTRS_VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::new(1, 4);
const MAX_HEADERS: usize = 2016;
const MAX_ARRAY_BATCH: usize = 20;

/// The longest request line a client may send, its newline not counted. The
/// largest legitimate request is a transaction to broadcast, in hex; a client
/// that sends more without a newline is disconnected instead of having the
/// line buffered without end.
const MAX_ELECTRUM_LINE_BYTES: usize = 1024 * 1024;
/// A client that sends nothing for this long is disconnected. Electrum clients
/// ping (`server.ping`) every few minutes to keep a connection open, and other
/// Electrum servers close an idle session after the same ten minutes.
const ELECTRUM_READ_TIMEOUT: Duration = Duration::from_secs(600);
/// A client that takes none of what it is sent for this long is disconnected,
/// so that one that stops reading does not hold its connection for good.
const ELECTRUM_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// The most connections served at once; each takes two threads. Those past it
/// are closed as they are accepted.
const MAX_ELECTRUM_CONNECTIONS: usize = 1024;
/// How often, at most, refused connections are reported.
const REFUSED_LOG_INTERVAL: Duration = Duration::from_secs(10);

#[cfg(feature = "electrum-discovery")]
use crate::electrum::{DiscoveryManager, ServerFeatures};

fn invalid_params(msg: impl Into<String>) -> Error {
    ErrorKind::InvalidParams(msg.into()).into()
}

// TODO: Sha256dHash should be a generic hash-container (since script hash is single SHA256)
fn hash_from_value(val: Option<&Value>) -> Result<Sha256dHash> {
    let script_hash = val.ok_or_else(|| invalid_params("missing hash"))?;
    let script_hash = script_hash
        .as_str()
        .ok_or_else(|| invalid_params("non-string hash"))?;
    let script_hash = script_hash
        .parse()
        .map_err(|_| invalid_params("non-hex hash"))?;
    Ok(script_hash)
}

fn usize_from_value(val: Option<&Value>, name: &str) -> Result<usize> {
    let val = val.ok_or_else(|| invalid_params(format!("missing {}", name)))?;
    let val = val
        .as_u64()
        .ok_or_else(|| invalid_params(format!("non-integer {}", name)))?;
    Ok(val as usize)
}

fn usize_from_value_or(val: Option<&Value>, name: &str, default: usize) -> Result<usize> {
    if val.is_none() {
        return Ok(default);
    }
    usize_from_value(val, name)
}

fn bool_from_value(val: Option<&Value>, name: &str) -> Result<bool> {
    let val = val.ok_or_else(|| invalid_params(format!("missing {}", name)))?;
    let val = val
        .as_bool()
        .ok_or_else(|| invalid_params(format!("not a bool {}", name)))?;
    Ok(val)
}

fn bool_from_value_or(val: Option<&Value>, name: &str, default: bool) -> Result<bool> {
    if val.is_none() {
        return Ok(default);
    }
    bool_from_value(val, name)
}

// JSON-RPC 2.0 error codes (https://www.jsonrpc.org/specification#error_object),
// plus the application-level codes used by ElectrumX and romanz/electrs.
#[repr(i16)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonRpcV2Error {
    ParseError = -32700,
    InvalidRequest = -32600,
    MethodNotFound = -32601,
    InvalidParams = -32602,
    InternalError = -32603,
    BadRequest = 1,
    DaemonError = 2,
}

impl JsonRpcV2Error {
    #[inline]
    fn into_i16(self) -> i16 {
        self as i16
    }
}

fn jsonrpc_code(e: &Error) -> JsonRpcV2Error {
    match e.kind() {
        ErrorKind::InvalidParams(_) => JsonRpcV2Error::InvalidParams,
        ErrorKind::TooPopular => JsonRpcV2Error::BadRequest,
        ErrorKind::RpcError(..) => JsonRpcV2Error::DaemonError,
        _ => JsonRpcV2Error::InternalError,
    }
}

#[inline]
fn json_rpc_error(
    input: impl core::fmt::Display,
    id: Option<&Value>,
    code: JsonRpcV2Error,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(&Value::Null),
        "error": {
            "code": code.into_i16(),
            "message": format!("{}", input),
        },
    })
}

// TODO: implement caching and delta updates
#[trace]
fn get_status_hash(txs: Vec<(Txid, Option<BlockId>)>, query: &Query) -> Option<FullHash> {
    if txs.is_empty() {
        None
    } else {
        let mut engine = sha256::Hash::engine();
        for (txid, blockid) in txs {
            let is_mempool = blockid.is_none();
            let has_unconfirmed_parents = is_mempool
                .and_then(|| Some(query.has_unconfirmed_parents(&txid)))
                .unwrap_or(false);
            let height = get_electrum_height(blockid, has_unconfirmed_parents);
            let part = format!("{}:{}:", txid, height);
            engine.input(part.as_bytes());
        }
        Some(sha256::Hash::from_engine(engine).to_byte_array())
    }
}

macro_rules! conditionally_log_rpc_event {
    ($self:ident, $event:expr) => {
        if $self.rpc_logging.enabled {
            $self.log_rpc_event($event);
        }
    };
}

struct Connection {
    query: Arc<Query>,
    last_header_entry: Option<HeaderEntry>,
    status_hashes: HashMap<Sha256dHash, Value>, // ScriptHash -> StatusHash
    stream: TcpStream,
    addr: SocketAddr,
    sender: SyncSender<Message>,
    stats: Arc<Stats>,
    txs_limit: usize,
    #[cfg(feature = "electrum-discovery")]
    discovery: Option<Arc<DiscoveryManager>>,
    rpc_logging: RpcLogging,
    salt: String,
}

fn hash_ip_with_salt(salt: &str, ip: &str) -> String {
    let mut engine = sha256::Hash::engine();
    engine.input(salt.as_bytes());
    engine.input(ip.as_bytes());
    format!("{:x}", sha256::Hash::from_engine(engine))
}

impl Connection {
    pub fn new(
        query: Arc<Query>,
        stream: TcpStream,
        addr: SocketAddr,
        sender: SyncSender<Message>,
        stats: Arc<Stats>,
        txs_limit: usize,
        #[cfg(feature = "electrum-discovery")] discovery: Option<Arc<DiscoveryManager>>,
        rpc_logging: RpcLogging,
        salt: String,
    ) -> Connection {
        Connection {
            query,
            last_header_entry: None, // disable header subscription for now
            status_hashes: HashMap::new(),
            stream,
            addr,
            sender,
            stats,
            txs_limit,
            #[cfg(feature = "electrum-discovery")]
            discovery,
            rpc_logging,
            salt,
        }
    }

    fn blockchain_headers_subscribe(&mut self) -> Result<Value> {
        let entry = self.query.chain().best_header();
        let hex_header = serialize_hex(entry.header());
        let result = json!({"hex": hex_header, "height": entry.height()});
        self.last_header_entry = Some(entry);
        Ok(result)
    }

    fn server_version(&self) -> Result<Value> {
        Ok(json!([
            format!("electrs-esplora {}", ELECTRS_VERSION),
            PROTOCOL_VERSION
        ]))
    }

    fn server_banner(&self) -> Result<Value> {
        Ok(json!(self.query.config().electrum_banner.clone()))
    }

    #[cfg(feature = "electrum-discovery")]
    fn server_features(&self) -> Result<Value> {
        let discovery = self
            .discovery
            .as_ref()
            .chain_err(|| "discovery is disabled")?;
        Ok(json!(discovery.our_features()))
    }

    fn server_donation_address(&self) -> Result<Value> {
        Ok(Value::Null)
    }

    fn server_peers_subscribe(&self) -> Result<Value> {
        #[cfg(feature = "electrum-discovery")]
        let servers = self
            .discovery
            .as_ref()
            .map_or_else(|| json!([]), |d| json!(d.get_servers()));

        #[cfg(not(feature = "electrum-discovery"))]
        let servers = json!([]);

        Ok(servers)
    }

    #[cfg(feature = "electrum-discovery")]
    fn server_add_peer(&self, params: &[Value]) -> Result<Value> {
        let discovery = self
            .discovery
            .as_ref()
            .chain_err(|| "discovery is disabled")?;

        let features = params
            .get(0)
            .ok_or_else(|| invalid_params("missing features param"))?
            .clone();
        let features =
            serde_json::from_value(features).map_err(|_| invalid_params("invalid features"))?;

        discovery.add_server_request(self.addr.ip(), features)?;
        Ok(json!(true))
    }

    fn mempool_get_fee_histogram(&self) -> Result<Value> {
        Ok(json!(&self.query.mempool().backlog_stats().fee_histogram))
    }

    fn blockchain_block_header(&self, params: &[Value]) -> Result<Value> {
        let height = usize_from_value(params.get(0), "height")?;
        let cp_height = usize_from_value_or(params.get(1), "cp_height", 0)?;

        let raw_header_hex: String = self
            .query
            .chain()
            .header_by_height(height)
            .map(|entry| serialize_hex(entry.header()))
            .chain_err(|| "missing header")?;

        if cp_height == 0 {
            return Ok(json!(raw_header_hex));
        }
        let (branch, root) = get_header_merkle_proof(self.query.chain(), height, cp_height)?;

        Ok(json!({
            "header": raw_header_hex,
            "root": root,
            "branch": branch
        }))
    }

    fn blockchain_block_headers(&self, params: &[Value]) -> Result<Value> {
        let start_height = usize_from_value(params.get(0), "start_height")?;
        let count = MAX_HEADERS.min(usize_from_value(params.get(1), "count")?);
        let cp_height = usize_from_value_or(params.get(2), "cp_height", 0)?;
        let heights: Vec<usize> = (start_height..(start_height + count)).collect();
        let headers: Vec<String> = heights
            .into_iter()
            .filter_map(|height| {
                self.query
                    .chain()
                    .header_by_height(height)
                    .map(|entry| serialize_hex(entry.header()))
            })
            .collect();

        if count == 0 || cp_height == 0 {
            return Ok(json!({
                "count": headers.len(),
                "hex": headers.join(""),
                "max": MAX_HEADERS,
            }));
        }

        let (branch, root) =
            get_header_merkle_proof(self.query.chain(), start_height + (count - 1), cp_height)?;

        Ok(json!({
            "count": headers.len(),
            "hex": headers.join(""),
            "max": MAX_HEADERS,
            "root": root,
            "branch" : branch,
        }))
    }

    #[trace]
    fn blockchain_estimatefee(&self, params: &[Value]) -> Result<Value> {
        let conf_target = usize_from_value(params.get(0), "blocks_count")?;
        let fee_rate = self
            .query
            .estimate_fee(conf_target as u16)
            .chain_err(|| format!("cannot estimate fee for {} blocks", conf_target))?;
        // convert from sat/b to BTC/kB, as expected by Electrum clients
        Ok(json!(fee_rate / 100_000f64))
    }

    fn blockchain_relayfee(&self) -> Result<Value> {
        let relayfee = self.query.get_relayfee()?;
        // convert from sat/b to BTC/kB, as expected by Electrum clients
        Ok(json!(relayfee / 100_000f64))
    }

    fn blockchain_scripthash_subscribe(&mut self, params: &[Value]) -> Result<Value> {
        let script_hash = hash_from_value(params.get(0))?;

        let history_txids = get_history(&self.query, &script_hash[..], self.txs_limit)?;
        let status_hash = get_status_hash(history_txids, &self.query)
            .map_or(Value::Null, |h| json!(h.to_lower_hex_string()));

        if let None = self.status_hashes.insert(script_hash, status_hash.clone()) {
            self.stats.subscriptions.inc();
        }
        Ok(status_hash)
    }

    fn blockchain_scripthash_unsubscribe(&mut self, params: &[Value]) -> Result<Value> {
        let script_hash = hash_from_value(params.get(0))?;

        match self.status_hashes.remove(&script_hash) {
            None => Ok(json!(false)),
            Some(_) => {
                self.stats.subscriptions.dec();
                Ok(json!(true))
            }
        }
    }

    #[cfg(not(feature = "liquid"))]
    fn blockchain_scripthash_get_balance(&self, params: &[Value]) -> Result<Value> {
        let script_hash = hash_from_value(params.get(0))?;
        let (chain_stats, mempool_stats) = self.query.stats(&script_hash[..]);

        Ok(json!({
            "confirmed": chain_stats.funded_txo_sum - chain_stats.spent_txo_sum,
            "unconfirmed": mempool_stats.funded_txo_sum as i64 - mempool_stats.spent_txo_sum as i64,
        }))
    }

    fn blockchain_scripthash_get_history(&self, params: &[Value]) -> Result<Value> {
        let script_hash = hash_from_value(params.get(0))?;
        let history_txids = get_history(&self.query, &script_hash[..], self.txs_limit)?;

        Ok(json!(history_txids
            .into_iter()
            .map(|(txid, blockid)| {
                let is_mempool = blockid.is_none();
                let fee = is_mempool.and_then(|| self.query.get_mempool_tx_fee(&txid));
                let has_unconfirmed_parents = is_mempool
                    .and_then(|| Some(self.query.has_unconfirmed_parents(&txid)))
                    .unwrap_or(false);
                let height = get_electrum_height(blockid, has_unconfirmed_parents);
                GetHistoryResult { txid, height, fee }
            })
            .collect::<Vec<_>>()))
    }

    fn blockchain_scripthash_listunspent(&self, params: &[Value]) -> Result<Value> {
        let script_hash = hash_from_value(params.get(0))?;
        let utxos = self.query.utxo(&script_hash[..])?;

        let to_json = |utxo: Utxo| {
            let json = json!({
                "height": utxo.confirmed.map_or(0, |b| b.height),
                "tx_pos": utxo.vout,
                "tx_hash": utxo.txid,
                "value": utxo.value,
            });

            #[cfg(feature = "liquid")]
            let json = {
                let mut json = json;
                json["asset"] = json!(utxo.asset);
                json["nonce"] = json!(utxo.nonce);
                json
            };

            json
        };

        Ok(json!(Value::Array(
            utxos.into_iter().map(to_json).collect()
        )))
    }

    fn blockchain_transaction_broadcast(&self, params: &[Value]) -> Result<Value> {
        let tx = params.get(0).ok_or_else(|| invalid_params("missing tx"))?;
        let tx = tx
            .as_str()
            .ok_or_else(|| invalid_params("non-string tx"))?
            .to_string();
        let txid = self.query.broadcast_raw(&tx)?;
        if let Err(e) = self.sender.try_send(Message::PeriodicUpdate) {
            warn!("failed to issue PeriodicUpdate after broadcast: {}", e);
        }
        Ok(json!(txid))
    }

    fn blockchain_transaction_get(&self, params: &[Value]) -> Result<Value> {
        let tx_hash = Txid::from(hash_from_value(params.get(0))?);
        let verbose = match params.get(1) {
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid_params("non-bool verbose value"))?,
            None => false,
        };

        // FIXME: implement verbose support
        if verbose {
            bail!("verbose transactions are currently unsupported");
        }

        let rawtx = self
            .query
            .lookup_raw_txn(&tx_hash)
            .chain_err(|| "missing transaction")?;
        Ok(json!(rawtx.to_lower_hex_string()))
    }

    #[trace]
    fn blockchain_transaction_get_merkle(&self, params: &[Value]) -> Result<Value> {
        let txid = Txid::from(hash_from_value(params.get(0))?);
        let height = usize_from_value(params.get(1), "height")?;
        let blockid = self
            .query
            .chain()
            .tx_confirming_block(&txid)
            .ok_or_else(|| "tx not found or is unconfirmed")?;
        if blockid.height != height {
            return Err(invalid_params("invalid confirmation height provided"));
        }
        let (merkle, pos) = get_tx_merkle_proof(self.query.chain(), &txid, &blockid.hash)
            .chain_err(|| "cannot create merkle proof")?;
        Ok(json!({
            "block_height": blockid.height,
            "merkle": merkle,
            "pos": pos
        }))
    }

    fn blockchain_transaction_id_from_pos(&self, params: &[Value]) -> Result<Value> {
        let height = usize_from_value(params.get(0), "height")?;
        let tx_pos = usize_from_value(params.get(1), "tx_pos")?;
        let want_merkle = bool_from_value_or(params.get(2), "merkle", false)?;

        let (txid, merkle) = get_id_from_pos(self.query.chain(), height, tx_pos, want_merkle)?;

        if !want_merkle {
            return Ok(json!(txid));
        }

        Ok(json!({
            "tx_hash": txid,
            "merkle" : merkle
        }))
    }

    #[trace(method = %method)]
    fn handle_command(&mut self, method: &str, params: &[Value], id: &Value) -> Result<Value> {
        let timer = self
            .stats
            .latency
            .with_label_values(&[method])
            .start_timer();

        let result = match method {
            "blockchain.block.header" => self.blockchain_block_header(&params),
            "blockchain.block.headers" => self.blockchain_block_headers(&params),
            "blockchain.estimatefee" => self.blockchain_estimatefee(&params),
            "blockchain.headers.subscribe" => self.blockchain_headers_subscribe(),
            "blockchain.relayfee" => self.blockchain_relayfee(),
            #[cfg(not(feature = "liquid"))]
            "blockchain.scripthash.get_balance" => self.blockchain_scripthash_get_balance(&params),
            "blockchain.scripthash.get_history" => self.blockchain_scripthash_get_history(&params),
            "blockchain.scripthash.listunspent" => self.blockchain_scripthash_listunspent(&params),
            "blockchain.scripthash.subscribe" => self.blockchain_scripthash_subscribe(&params),
            "blockchain.scripthash.unsubscribe" => self.blockchain_scripthash_unsubscribe(&params),
            "blockchain.transaction.broadcast" => self.blockchain_transaction_broadcast(&params),
            "blockchain.transaction.get" => self.blockchain_transaction_get(&params),
            "blockchain.transaction.get_merkle" => self.blockchain_transaction_get_merkle(&params),
            "blockchain.transaction.id_from_pos" => {
                self.blockchain_transaction_id_from_pos(&params)
            }
            "mempool.get_fee_histogram" => self.mempool_get_fee_histogram(),
            "server.banner" => self.server_banner(),
            "server.donation_address" => self.server_donation_address(),
            "server.peers.subscribe" => self.server_peers_subscribe(),
            "server.ping" => Ok(Value::Null),
            "server.version" => self.server_version(),

            #[cfg(feature = "electrum-discovery")]
            "server.features" => self.server_features(),
            #[cfg(feature = "electrum-discovery")]
            "server.add_peer" => self.server_add_peer(&params),

            &_ => {
                warn!("rpc #{} unknown method {} {:?}", id, method, params);
                return Ok(json_rpc_error(
                    format!("unknown method {}", method),
                    Some(id),
                    JsonRpcV2Error::MethodNotFound,
                ));
            }
        };
        timer.observe_duration();
        Ok(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(e) => {
                warn!(
                    "rpc #{} {} {:?} failed: {}",
                    id,
                    method,
                    params,
                    e.display_chain()
                );
                json_rpc_error(&e, Some(id), jsonrpc_code(&e))
            }
        })
    }

    #[trace]
    fn update_subscriptions(&mut self) -> Result<Vec<Value>> {
        let timer = self
            .stats
            .latency
            .with_label_values(&["periodic_update"])
            .start_timer();
        let mut result = vec![];
        if let Some(ref mut last_entry) = self.last_header_entry {
            let entry = self.query.chain().best_header();
            if *last_entry != entry {
                *last_entry = entry;
                let hex_header = serialize_hex(last_entry.header());
                let header = json!({"hex": hex_header, "height": last_entry.height()});
                result.push(json!({
                    "jsonrpc": "2.0",
                    "method": "blockchain.headers.subscribe",
                    "params": [header]}));
            }
        }
        for (script_hash, status_hash) in self.status_hashes.iter_mut() {
            let history_txids = get_history(&self.query, &script_hash[..], self.txs_limit)?;
            let new_status_hash = get_status_hash(history_txids, &self.query)
                .map_or(Value::Null, |h| json!(h.to_lower_hex_string()));
            if new_status_hash == *status_hash {
                continue;
            }
            result.push(json!({
                "jsonrpc": "2.0",
                "method": "blockchain.scripthash.subscribe",
                "params": [script_hash, new_status_hash]}));
            *status_hash = new_status_hash;
        }
        timer.observe_duration();
        Ok(result)
    }

    fn log_rpc_event(&self, mut log: Value) {
        let real_ip = self.addr.ip().to_string();
        let ip_to_log = if self.rpc_logging.anonymize_ip {
            hash_ip_with_salt(&self.salt, &real_ip)
        } else {
            real_ip
        };

        log.as_object_mut().unwrap().insert(
            "source".into(),
            json!({
                "ip": ip_to_log,
                "port": self.addr.port(),
            }),
        );
        println!("{}", log);
    }

    fn send_values(&mut self, values: &[Value]) -> Result<()> {
        for value in values {
            let line = value.to_string() + "\n";
            self.stream
                .write_all(line.as_bytes())
                .chain_err(|| format!("failed to send response ({} bytes)", line.len()))?;
        }
        Ok(())
    }

    #[trace]
    fn handle_replies(&mut self, receiver: Receiver<Message>) -> Result<()> {
        let empty_params = json!([]);
        loop {
            let msg = receiver.recv().chain_err(|| "channel closed")?;
            trace!("RPC {:?}", msg);
            match msg {
                Message::Request(line) => {
                    let reply = match from_str::<Value>(&line) {
                        Ok(Value::Array(arr)) => {
                            if arr.len() > MAX_ARRAY_BATCH {
                                bail!(
                                    "Too many elements in batch requests {} max:{}",
                                    arr.len(),
                                    MAX_ARRAY_BATCH
                                );
                            }
                            let mut result = Vec::with_capacity(arr.len());
                            for el in arr {
                                result.push(self.handle_value(el, &empty_params));
                            }
                            Value::Array(result)
                        }
                        Ok(cmd) => self.handle_value(cmd, &empty_params),
                        Err(err) => {
                            warn!("[{}] invalid JSON request: {}", self.addr, err);
                            json_rpc_error("parse error", None, JsonRpcV2Error::ParseError)
                        }
                    };
                    self.send_values(&[reply])?
                }
                Message::PeriodicUpdate => {
                    let values = self
                        .update_subscriptions()
                        .chain_err(|| "failed to update subscriptions")?;
                    self.send_values(&values)?
                }
                Message::Done => return Ok(()),
            }
        }
    }

    fn handle_value(&mut self, cmd: Value, empty_params: &Value) -> Value {
        let start_time = Instant::now();
        match (
            cmd.get("method"),
            cmd.get("params").unwrap_or_else(|| empty_params),
            cmd.get("id"),
        ) {
            (Some(&Value::String(ref method)), &Value::Array(ref params), Some(ref id)) => {
                let reply = self.handle_command(method, params, id).unwrap_or_else(|e| {
                    json_rpc_error(
                        format!("{} failed: {}", method, e),
                        Some(id),
                        JsonRpcV2Error::InternalError,
                    )
                });

                conditionally_log_rpc_event!(
                    self,
                    json!({
                        "event": "rpc_response",
                        "method": method,
                        "params": if self.rpc_logging.hide_params {
                                Value::Null
                            } else {
                                json!(params)
                            },
                        "request_size": serde_json::to_vec(&cmd).map(|v| v.len()).unwrap_or(0),
                        "response_size": reply.to_string().as_bytes().len(),
                        "duration_micros": start_time.elapsed().as_micros(),
                        "id": id,
                    })
                );

                reply
            }
            _ => {
                warn!("[{}] invalid request: {}", self.addr, cmd);
                json_rpc_error("invalid request", cmd.get("id"), JsonRpcV2Error::InvalidRequest)
            }
        }
    }

    #[trace]
    fn parse_requests(mut reader: BufReader<TcpStream>, tx: &SyncSender<Message>) -> Result<()> {
        loop {
            let line = match read_request_line(&mut reader, MAX_ELECTRUM_LINE_BYTES) {
                Ok(line) => line,
                // Nothing came within ELECTRUM_READ_TIMEOUT: an idle client.
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    debug!("closing idle connection: {}", e);
                    return Ok(());
                }
                Err(e) => return Err(e).chain_err(|| "failed to read a request"),
            };
            if line.is_empty() {
                return Ok(());
            } else {
                if line.starts_with(&[22, 3, 1]) {
                    // (very) naive SSL handshake detection
                    bail!("invalid request - maybe SSL-encrypted data?: {:?}", line)
                }
                match String::from_utf8(line) {
                    Ok(req) => tx
                        .send(Message::Request(req))
                        .chain_err(|| "channel closed")?,
                    Err(err) => {
                        bail!("invalid UTF8: {}", err)
                    }
                }
            }
        }
    }

    fn reader_thread(reader: BufReader<TcpStream>, tx: SyncSender<Message>) -> Result<()> {
        let result = Connection::parse_requests(reader, &tx);
        if let Err(e) = tx.send(Message::Done) {
            warn!("failed closing channel: {}", e);
        }
        result
    }

    pub fn run(mut self, receiver: Receiver<Message>) {
        // A connection takes a second descriptor and a second thread; when the
        // system has none to give, this connection is closed and the rest go on.
        let sender = self.sender.clone();
        let child = self
            .stream
            .try_clone()
            .map(BufReader::new)
            .and_then(|reader| {
                try_spawn_thread("reader", || Connection::reader_thread(reader, sender))
            });
        let child = match child {
            Ok(child) => child,
            Err(e) => {
                warn!("[{}] cannot serve connection: {}", self.addr, e);
                let _ = self.stream.shutdown(Shutdown::Both);
                return;
            }
        };

        self.stats.clients.inc();
        conditionally_log_rpc_event!(self, json!({ "event": "connection_established" }));

        if let Err(e) = self.handle_replies(receiver) {
            if is_disconnect(&e) {
                // client went away mid-exchange (broken pipe / reset) — not actionable
                debug!("[{}] connection closed by client: {}", self.addr, e);
            } else {
                error!(
                    "[{}] connection handling failed: {}",
                    self.addr,
                    e.display_chain().to_string()
                );
            }
        }
        self.stats.clients.dec();
        self.stats
            .subscriptions
            .sub(self.status_hashes.len() as i64);

        debug!("[{}] shutting down connection", self.addr);
        conditionally_log_rpc_event!(self, json!({ "event": "connection_closed" }));

        let _ = self.stream.shutdown(Shutdown::Both);
        if let Err(err) = child.join().expect("receiver panicked") {
            error!("[{}] receiver failed: {}", self.addr, err);
        }
    }
}

/// Read one request line, its newline included, of at most `max` bytes before
/// the newline. An empty line is the end of the stream; a longer line is an
/// error, found without buffering more than `max` bytes of it.
fn read_request_line<R: BufRead>(reader: &mut R, max: usize) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(max as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() > max && line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("request line is longer than {} bytes", max),
        ));
    }
    Ok(line)
}

/// The connections being served, counted so that no more than `max` are.
#[derive(Clone)]
struct ConnectionLimiter {
    active: Arc<AtomicUsize>,
    max: usize,
}

/// One of the limiter's places, given back when dropped.
struct ConnectionSlot(Arc<AtomicUsize>);

impl ConnectionLimiter {
    fn new(max: usize) -> Self {
        ConnectionLimiter {
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// A place for one more connection, or None when `max` are being served.
    fn try_acquire(&self) -> Option<ConnectionSlot> {
        self.active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < self.max).then(|| active + 1)
            })
            .ok()
            .map(|_| ConnectionSlot(Arc::clone(&self.active)))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Set a new connection up: blocking, and with the timeouts that end one whose
/// client goes quiet or stops reading.
fn configure_stream(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(ELECTRUM_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(ELECTRUM_WRITE_TIMEOUT))
}

/// True if the error chain is rooted in a client disconnect (broken pipe /
/// connection reset / aborted), which is expected and shouldn't be logged as ERROR.
fn is_disconnect(err: &Error) -> bool {
    use std::io::ErrorKind::*;
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cause {
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io_err.kind(),
                BrokenPipe
                    | ConnectionReset
                    | ConnectionAborted
                    | UnexpectedEof
                    // a client that stopped reading (ELECTRUM_WRITE_TIMEOUT)
                    | WouldBlock
                    | TimedOut
            ) {
                return true;
            }
        }
        cause = e.source();
    }
    false
}

#[trace]
fn get_history(
    query: &Query,
    scripthash: &[u8],
    txs_limit: usize,
) -> Result<Vec<(Txid, Option<BlockId>)>> {
    // to avoid silently trunacting history entries, ask for one extra more than the limit and fail if it exists
    let history_txids = query.history_txids(scripthash, txs_limit + 1);
    ensure!(history_txids.len() <= txs_limit, ErrorKind::TooPopular);
    Ok(history_txids)
}

#[derive(Serialize, Debug)]
struct GetHistoryResult {
    #[serde(rename = "tx_hash")]
    txid: Txid,
    height: isize,
    #[serde(skip_serializing_if = "Option::is_none")]
    fee: Option<u64>,
}

#[derive(Debug)]
pub enum Message {
    Request(String),
    PeriodicUpdate,
    Done,
}

pub enum Notification {
    Periodic,
    Exit,
}

/// A connection the acceptor passes on, with its place among those served.
type AcceptedConnection = (TcpStream, SocketAddr, ConnectionSlot);

pub struct RPC {
    notification: Sender<Notification>,
    server: Option<thread::JoinHandle<()>>, // so we can join the server while dropping this ojbect
}

struct Stats {
    latency: HistogramVec,
    clients: Gauge,
    subscriptions: Gauge,
}

impl RPC {
    fn start_notifier(
        notification: Channel<Notification>,
        senders: Arc<Mutex<Vec<SyncSender<Message>>>>,
        acceptor: Sender<Option<AcceptedConnection>>,
    ) {
        spawn_thread("notification", move || {
            for msg in notification.receiver().iter() {
                let mut senders = senders.lock().unwrap();
                match msg {
                    Notification::Periodic => {
                        senders.retain(|sender| {
                            if let Err(TrySendError::Disconnected(_)) =
                                sender.try_send(Message::PeriodicUpdate)
                            {
                                false // drop disconnected clients
                            } else {
                                true
                            }
                        })
                    }
                    Notification::Exit => {
                        if acceptor.send(None).is_err() {
                            warn!("acceptor already shut down before Exit notification");
                        }
                    }
                }
            }
        });
    }

    fn start_acceptor(addr: SocketAddr, refused: Counter) -> Channel<Option<AcceptedConnection>> {
        let chan = Channel::unbounded();
        let acceptor = chan.sender();
        spawn_thread("acceptor", move || {
            let socket = create_socket(&addr);
            socket.listen(511).expect("setting backlog failed");
            socket
                .set_nonblocking(false)
                .expect("cannot set nonblocking to false");
            let listener = TcpListener::from(socket);
            let limiter = ConnectionLimiter::new(MAX_ELECTRUM_CONNECTIONS);
            // Refusals since the last report, and when that was.
            let mut unreported = 0u64;
            let mut last_report: Option<Instant> = None;

            info!("Electrum RPC server running on {}", addr);
            loop {
                let (stream, addr) = match listener.accept() {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        // Out of descriptors, or a connection reset before it
                        // was accepted: wait for the first to pass and go on.
                        warn!("failed to accept an Electrum connection: {}", e);
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                let slot = match limiter.try_acquire() {
                    Some(slot) => slot,
                    None => {
                        // Closed by dropping it, without a thread of its own.
                        refused.inc();
                        unreported += 1;
                        if last_report.map_or(true, |at| at.elapsed() >= REFUSED_LOG_INTERVAL) {
                            warn!(
                                "refused {} Electrum connections (last from {}): {} are being served",
                                unreported, addr, MAX_ELECTRUM_CONNECTIONS
                            );
                            unreported = 0;
                            last_report = Some(Instant::now());
                        }
                        continue;
                    }
                };
                if let Err(e) = configure_stream(&stream) {
                    debug!("[{}] failed to set up connection: {}", addr, e);
                    continue;
                }
                if acceptor.send(Some((stream, addr, slot))).is_err() {
                    break; // receiver dropped, server is shutting down
                }
            }
        });
        chan
    }

    pub fn start(
        config: Arc<Config>,
        query: Arc<Query>,
        metrics: &Metrics,
        salt_rwlock: Arc<RwLock<String>>
    ) -> RPC {
        let stats = Arc::new(Stats {
            latency: metrics.histogram_vec(
                HistogramOpts::new("electrum_rpc", "Electrum RPC latency (seconds)"),
                &["method"],
            ),
            clients: metrics.gauge(MetricOpts::new("electrum_clients", "# of Electrum clients")),
            subscriptions: metrics.gauge(MetricOpts::new(
                "electrum_subscriptions",
                "# of Electrum subscriptions",
            )),
        });
        stats.clients.set(0);
        stats.subscriptions.set(0);
        let refused = metrics.counter(MetricOpts::new(
            "electrum_refused_connections",
            "# of Electrum connections refused for being over the limit",
        ));

        let notification = Channel::unbounded();

        // Discovery is enabled when electrum-public-hosts is set
        #[cfg(feature = "electrum-discovery")]
        let discovery = config.electrum_public_hosts.clone().map(|hosts| {
            use crate::chain::genesis_hash;
            let features = ServerFeatures {
                hosts,
                server_version: format!("electrs-esplora {}", ELECTRS_VERSION),
                genesis_hash: genesis_hash(config.network_type),
                protocol_min: PROTOCOL_VERSION,
                protocol_max: PROTOCOL_VERSION,
                hash_function: "sha256".into(),
                pruning: None,
            };
            let discovery = Arc::new(DiscoveryManager::new(
                config.network_type,
                features,
                PROTOCOL_VERSION,
                config.electrum_announce,
                config.tor_proxy,
            ));
            DiscoveryManager::spawn_jobs_thread(Arc::clone(&discovery));
            discovery
        });

        let rpc_addr = config.electrum_rpc_addr;
        let txs_limit = config.electrum_txs_limit;

        RPC {
            notification: notification.sender(),
            server: Some(spawn_thread("rpc", move || {
                let senders = Arc::new(Mutex::new(Vec::<SyncSender<Message>>::new()));

                let acceptor = RPC::start_acceptor(rpc_addr, refused);
                RPC::start_notifier(notification, senders.clone(), acceptor.sender());

                let mut threads = HashMap::new();
                let (garbage_sender, garbage_receiver) = crossbeam_channel::unbounded();

                while let Some((stream, addr, slot)) = acceptor.receiver().recv().unwrap() {
                    // explicitly scope the shadowed variables for the new thread
                    let query = Arc::clone(&query);
                    let stats = Arc::clone(&stats);
                    let garbage_sender = garbage_sender.clone();
                    let rpc_logging = config.rpc_logging.clone();
                    #[cfg(feature = "electrum-discovery")]
                    let discovery = discovery.clone();

                    let (sender, receiver) = mpsc::sync_channel(10);
                    senders.lock().unwrap().push(sender.clone());

                    let salt = salt_rwlock.read().unwrap().clone();

                    let spawned = try_spawn_thread("peer", move || {
                        // Held for as long as the connection is served.
                        let _slot = slot;
                        debug!("[{}] connected peer", addr);
                        let conn = Connection::new(
                            query,
                            stream,
                            addr,
                            sender,
                            stats,
                            txs_limit,
                            #[cfg(feature = "electrum-discovery")]
                            discovery,
                            rpc_logging,
                            salt,
                        );
                        conn.run(receiver);
                        debug!("[{}] disconnected peer", addr);
                        let _ = garbage_sender.send(std::thread::current().id());
                    });
                    // No thread to serve it with: the connection is dropped,
                    // which closes it and gives its place back.
                    let spawned = match spawned {
                        Ok(spawned) => spawned,
                        Err(e) => {
                            warn!("[{}] cannot serve connection: {}", addr, e);
                            continue;
                        }
                    };

                    trace!("[{}] spawned {:?}", addr, spawned.thread().id());
                    threads.insert(spawned.thread().id(), spawned);
                    while let Ok(id) = garbage_receiver.try_recv() {
                        if let Some(thread) = threads.remove(&id) {
                            trace!("[{}] joining {:?}", addr, id);
                            if let Err(error) = thread.join() {
                                error!("failed to join {:?}: {:?}", id, error);
                            }
                        }
                    }
                }

                trace!("closing {} RPC connections", senders.lock().unwrap().len());
                for sender in senders.lock().unwrap().iter() {
                    let _ = sender.send(Message::Done);
                }

                for (id, thread) in threads {
                    trace!("joining {:?}", id);
                    if let Err(error) = thread.join() {
                        error!("failed to join {:?}: {:?}", id, error);
                    }
                }

                trace!("RPC connections are closed");
            })),
        }
    }

    pub fn notify(&self) {
        self.notification.send(Notification::Periodic).unwrap();
    }
}

impl Drop for RPC {
    fn drop(&mut self) {
        trace!("stop accepting new RPCs");
        self.notification.send(Notification::Exit).unwrap();
        if let Some(handle) = self.server.take() {
            handle.join().unwrap();
        }
        trace!("RPC server is stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_request_line_is_bounded() {
        use std::io::Cursor;

        // Lines of any length up to the limit, each with its newline.
        let mut input = Cursor::new(b"{\"id\":1}\n\n12345678\nrest".to_vec());
        assert_eq!(read_request_line(&mut input, 8).unwrap(), b"{\"id\":1}\n");
        assert_eq!(read_request_line(&mut input, 8).unwrap(), b"\n");
        assert_eq!(read_request_line(&mut input, 8).unwrap(), b"12345678\n");
        // The stream ends: what came without a newline, then nothing.
        assert_eq!(read_request_line(&mut input, 8).unwrap(), b"rest");
        assert!(read_request_line(&mut input, 8).unwrap().is_empty());

        // One byte too many before the newline.
        let mut input = Cursor::new(b"123456789\n".to_vec());
        let err = read_request_line(&mut input, 8).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // A stream that never sends a newline is given up on after the limit,
        // with no more than that read from it.
        let mut endless = io::repeat(b'a').take(1 << 40);
        let mut reader = BufReader::with_capacity(64, &mut endless);
        let err = read_request_line(&mut reader, MAX_ELECTRUM_LINE_BYTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        drop(reader);
        let read = (1u64 << 40) - endless.limit();
        assert!(read <= MAX_ELECTRUM_LINE_BYTES as u64 + 1 + 64, "{} bytes read", read);
    }

    #[test]
    fn test_connection_limiter_caps_and_frees() {
        let limiter = ConnectionLimiter::new(2);
        let first = limiter.try_acquire().expect("first connection");
        let second = limiter.try_acquire().expect("second connection");
        assert!(limiter.try_acquire().is_none());
        assert!(limiter.try_acquire().is_none());

        // A connection that ends frees its place, on whatever thread it ends.
        thread::spawn(move || drop(first)).join().unwrap();
        let third = limiter.try_acquire().expect("a place was freed");
        assert!(limiter.try_acquire().is_none());

        drop((second, third));
        assert_eq!(limiter.active.load(Ordering::Acquire), 0);

        // Many threads asking at once never get more than the limit.
        let limiter = ConnectionLimiter::new(8);
        let held: Vec<_> = (0..32)
            .map(|_| {
                let limiter = limiter.clone();
                thread::spawn(move || limiter.try_acquire())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|t| t.join().unwrap())
            .collect();
        assert_eq!(held.len(), 8);
    }

    #[test]
    fn test_idle_and_oversized_connections_are_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // A client that sends a line longer than the limit, never ending it.
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            let chunk = vec![b'a'; 64 * 1024];
            // The server stops reading and closes; the writes then fail.
            for _ in 0..(4 * MAX_ELECTRUM_LINE_BYTES / chunk.len()) {
                if stream.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        let (stream, _) = listener.accept().unwrap();
        configure_stream(&stream).unwrap();
        assert_eq!(stream.read_timeout().unwrap(), Some(ELECTRUM_READ_TIMEOUT));
        assert_eq!(stream.write_timeout().unwrap(), Some(ELECTRUM_WRITE_TIMEOUT));
        let (tx, rx) = mpsc::sync_channel(10);
        let result = Connection::reader_thread(BufReader::new(stream), tx);
        assert!(result.is_err(), "an oversized line is an error");
        assert!(matches!(rx.recv().unwrap(), Message::Done));
        client.join().unwrap();

        // A client that connects and sends nothing: the read times out and the
        // connection is closed, without an error.
        let client = TcpStream::connect(addr).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let (tx, rx) = mpsc::sync_channel(10);
        Connection::reader_thread(BufReader::new(stream), tx).unwrap();
        assert!(matches!(rx.recv().unwrap(), Message::Done));
        drop(client);
    }

    #[test]
    fn test_hash_ip_with_salt() {
        // SHA-256("test_salt" || "127.0.0.1")
        let result = hash_ip_with_salt("test_salt", "127.0.0.1");
        assert_eq!(
            result,
            "d474826bbd126d38bdfb1e61bf727a2d9a306ea1645071faf2638cc3891a2b30"
        );
    }
}
