mod analysis;
mod lookup;
#[cfg(feature = "scan")]
mod scan;
mod update;

use std::collections::{HashMap, HashSet};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use analysis::normalize::NormalizedTx;
use analysis::{
    BlockTxContext, Facets, analyze_tx, bitcoin_tx_from_bytes, facets, normalize_tx, schema,
    schema_ref,
};
use clap::{Parser, Subcommand};
use corepc_types::v30::GetRawTransactionVerboseWithPrevout as VerboseTx;
use rayon::prelude::*;

/// How often the scan prints a progress line. A full-chain walk runs for hours,
/// so silence is indistinguishable from a hang.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// Bitcoin tx fingerprint scanner and feature normalizer.
#[derive(Debug, Parser)]
#[command(name = "kernel-playground", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start a new scan from the tip down, writing it to a new DuckDB file.
    #[cfg(feature = "scan")]
    Start(scan::StartArgs),
    /// Continue an unfinished scan where its last commit left off.
    #[cfg(feature = "scan")]
    Resume(scan::ResumeArgs),
    /// Scan the blocks below the node's tip over RPC and write fingerprints.json.
    Update(update::UpdateArgs),
    /// Print the normalized feature column schema as JSON.
    Schema,
    /// Print a txid's fingerprint facets from bitcoind's RPC as JSON.
    ///
    /// Under CGI it takes the txid from the last segment of `PATH_INFO` and
    /// writes an HTTP response instead.
    Lookup { txid: Option<String> },
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), String> {
    match Cli::parse().command {
        #[cfg(feature = "scan")]
        Command::Start(args) => scan::run_start(args),
        #[cfg(feature = "scan")]
        Command::Resume(args) => scan::run_resume(args),
        Command::Update(args) => update::update(args).map_err(|e| e.to_string()),
        Command::Schema => {
            let schema = schema();
            println!(
                "{}",
                serde_json::to_string_pretty(&schema)
                    .map_err(|e| format!("serialize schema: {e}"))?
            );
            Ok(())
        }
        Command::Lookup { txid } => {
            if std::env::var_os("GATEWAY_INTERFACE").is_some() {
                lookup::cgi();
                return Ok(());
            }
            let txid = txid.ok_or("usage: lookup TXID")?;
            let body = lookup::lookup(&txid.to_lowercase()).map_err(|f| f.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&body).map_err(|e| format!("serialize: {e}"))?
            );
            Ok(())
        }
    }
}

/// Fingerprint facets of `verbose`, with its locktime judged against `block_height`.
///
/// Every input needs `vin[].prevout`.
fn analyze_verbose(verbose: &VerboseTx, block_height: i32) -> Result<Facets, String> {
    let (tx, prevouts) = fetch_prevouts(verbose)?;
    if tx.is_coinbase() {
        return Err("coinbase txs have no fingerprint".into());
    }
    let analysis = analyze_tx(&tx, &prevouts, block_height, "", &BlockTxContext::default())?;
    Ok(facets(&normalize_tx(&analysis)))
}

/// `verbose`'s tx and the outputs its inputs spend, none for a coinbase.
///
/// Every other tx needs `vin[].prevout` on each input.
fn fetch_prevouts(
    verbose: &VerboseTx,
) -> Result<(bitcoin::Transaction, Vec<bitcoin::TxOut>), String> {
    let bytes = hex::decode(&verbose.hex).map_err(|e| format!("tx hex: {e}"))?;
    let tx = bitcoin_tx_from_bytes(&bytes)?;
    if tx.is_coinbase() {
        return Ok((tx, Vec::new()));
    }
    if verbose.inputs.len() != tx.input.len() {
        return Err(format!(
            "{} vin entries for {} inputs",
            verbose.inputs.len(),
            tx.input.len()
        ));
    }
    let prevouts = verbose
        .inputs
        .iter()
        .enumerate()
        .map(|(i, vin)| {
            let p = vin
                .prevout
                .as_ref()
                .ok_or(format!("input {i} has no prevout"))?;
            Ok(bitcoin::TxOut {
                // Display of an f64 never uses an exponent, so this parses bitcoind's 8 decimals exactly.
                value: bitcoin::Amount::from_btc(p.value)
                    .map_err(|e| format!("input {i} value: {e}"))?,
                script_pubkey: bitcoin::ScriptBuf::from_bytes(
                    hex::decode(&p.script_pubkey.hex)
                        .map_err(|e| format!("input {i} script: {e}"))?,
                ),
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok((tx, prevouts))
}

/// Periodic scan progress on stderr, plus a skipped-tx tally.
///
/// Skipped transactions are counted rather than printed one by one: a bad run
/// could otherwise emit millions of lines, and the analysis now runs on rayon
/// threads where those prints would interleave.
struct Progress {
    total_blocks: u64,
    blocks: u64,
    rows: u64,
    skipped: u64,
    first_error: Option<String>,
    started: Instant,
    last_print: Instant,
}

impl Progress {
    fn new(total_blocks: u64) -> Self {
        let now = Instant::now();
        Self {
            total_blocks,
            blocks: 0,
            rows: 0,
            skipped: 0,
            first_error: None,
            started: now,
            last_print: now,
        }
    }

    fn record(&mut self, height: i32, outcome: &BlockOutcome) {
        self.blocks += 1;
        self.rows += outcome.rows;
        self.skipped += outcome.skipped;
        if self.first_error.is_none() {
            self.first_error.clone_from(&outcome.first_error);
        }

        if self.last_print.elapsed() >= PROGRESS_INTERVAL {
            self.print(height);
            self.last_print = Instant::now();
        }
    }

    fn print(&self, height: i32) {
        let elapsed = self.started.elapsed().as_secs_f64();
        let bps = if elapsed > 0.0 {
            self.blocks as f64 / elapsed
        } else {
            0.0
        };
        // Blocks remaining at the current rate; the walk runs tip-to-genesis, so
        // `height` alone does not say how much is left.
        let eta = if bps > 0.0 {
            format_duration(((self.total_blocks - self.blocks) as f64 / bps) as u64)
        } else {
            "?".to_string()
        };
        eprintln!(
            "  height {height}: {}/{} blocks, {} rows, {:.1} blocks/s, eta {eta}",
            self.blocks, self.total_blocks, self.rows, bps
        );
    }

    fn finish(&self) {
        let elapsed = self.started.elapsed().as_secs_f64();
        eprintln!(
            "scanned {} block(s), {} tx in {} ({:.1} blocks/s)",
            self.blocks,
            self.rows,
            format_duration(elapsed as u64),
            if elapsed > 0.0 {
                self.blocks as f64 / elapsed
            } else {
                0.0
            }
        );
        if self.skipped > 0 {
            eprintln!(
                "warn: skipped {} tx that failed analysis; first was {}",
                self.skipped,
                self.first_error.as_deref().unwrap_or("unknown")
            );
        }
    }
}

fn format_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Destination for normalized feature rows.
///
/// One implementation per output format; `walk` holds it boxed so adding a
/// format is a new impl rather than a change to the block walk.
#[cfg_attr(not(feature = "scan"), allow(dead_code))]
trait RowSink {
    /// Accept one row. `columns` is the feature schema `norm.x` is aligned with.
    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String>;

    /// Mark `block` done. Every row pushed since the previous call belongs to it.
    fn end_block(&mut self, block: &BlockOutcome) -> Result<(), String>;

    /// Flush anything buffered and close the output, returning rows written.
    fn finish(self: Box<Self>) -> Result<u64, String>;
}

/// Analyze a block's txs, with `prevouts[i]` the outputs spent by `txs[i]`, into `sink`.
fn analyze_txs(
    height: i32,
    block_hash: String,
    txs: &[bitcoin::Transaction],
    prevouts: &[Vec<bitcoin::TxOut>],
    sink: &mut dyn RowSink,
) -> Result<BlockOutcome, String> {
    let block_ctxs = build_cpfp_context(txs);

    // Analysis is pure over owned data, so it fans out across the block's txs.
    // `collect` keeps rows in block order. Coinbase txs are built by pool
    // software rather than a wallet, so they are not part of the output.
    let rows: Vec<Result<(i32, NormalizedTx), String>> = txs
        .par_iter()
        .zip(prevouts.par_iter())
        .zip(block_ctxs.par_iter())
        .enumerate()
        .filter(|(_, ((tx, _), _))| !tx.is_coinbase())
        .map(|(tx_index, ((tx, prevouts), block_ctx))| {
            match analyze_tx(tx, prevouts, height, &block_hash, block_ctx) {
                Ok(analysis) => Ok((tx_index as i32, normalize_tx(&analysis))),
                // Reported back to the caller rather than printed here: this
                // closure runs on rayon threads, where prints interleave.
                Err(err) => Err(format!("tx {block_hash}:{tx_index}: {err}")),
            }
        })
        .collect();

    let mut outcome = BlockOutcome {
        height,
        tx_count: txs.len() as u64,
        hash: block_hash,
        ..Default::default()
    };
    for row in &rows {
        match row {
            Ok((tx_index, norm)) => {
                sink.push(*tx_index, norm, &schema_ref().columns)?;
                outcome.rows += 1;
            }
            Err(err) => {
                outcome.skipped += 1;
                if outcome.first_error.is_none() {
                    outcome.first_error = Some(err.clone());
                }
            }
        }
    }

    Ok(outcome)
}

/// What one block contributed to the scan.
#[derive(Debug, Default, Clone)]
#[cfg_attr(not(feature = "scan"), allow(dead_code))]
struct BlockOutcome {
    height: i32,
    hash: String,
    /// Every tx in the block, coinbase included.
    tx_count: u64,
    rows: u64,
    skipped: u64,
    /// One sample error, so a run can show *why* txs are being skipped without
    /// emitting a line per failure.
    first_error: Option<String>,
}

fn build_cpfp_context(txs: &[bitcoin::Transaction]) -> Vec<BlockTxContext> {
    let txid_to_index: HashMap<bitcoin::Txid, usize> = txs
        .iter()
        .enumerate()
        .map(|(i, tx)| (tx.compute_txid(), i))
        .collect();

    let mut parents_with_child: HashSet<usize> = HashSet::new();
    let mut children_with_parent: HashSet<usize> = HashSet::new();

    for (child_idx, tx) in txs.iter().enumerate() {
        if tx.is_coinbase() {
            continue;
        }
        for input in &tx.input {
            if let Some(&parent_idx) = txid_to_index.get(&input.previous_output.txid)
                && parent_idx < child_idx
            {
                parents_with_child.insert(parent_idx);
                children_with_parent.insert(child_idx);
            }
        }
    }

    (0..txs.len())
        .map(|i| BlockTxContext {
            spends_same_block_parent: children_with_parent.contains(&i),
            has_same_block_child: parents_with_child.contains(&i),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Synthetic normalized row; `x` must be schema-wide.
    fn row(height: i32, i: usize, columns: &[String]) -> NormalizedTx {
        let x = columns
            .iter()
            .enumerate()
            .map(|(j, name)| {
                if name == "fp_version" {
                    2.0
                } else if (i + j).is_multiple_of(3) {
                    1.0
                } else {
                    0.0
                }
            })
            .collect();
        NormalizedTx {
            block_height: height,
            x,
        }
    }

    /// Fresh path for one test's scan file; tests run in parallel, so each uses its own name.
    pub(crate) fn db_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("kp_duckdb_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.duckdb"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("duckdb.wal"));
        path
    }

    /// Rows per synthetic block: some blocks write none, like coinbase-only ones.
    pub(crate) fn rows_in(height: i32) -> usize {
        (height % 3) as usize
    }

    /// Feed blocks `from` down to `to`, the way `walk` drives the sink.
    pub(crate) fn feed(sink: &mut dyn RowSink, from: i32, to: i32) {
        let columns = &schema_ref().columns;
        for height in (to..=from).rev() {
            let n = rows_in(height);
            for i in 0..n {
                // tx_index 0 is the coinbase, which is never written.
                sink.push(i as i32 + 1, &row(height, i, columns), columns)
                    .unwrap();
            }
            sink.end_block(&BlockOutcome {
                height,
                hash: format!("hash{height}"),
                tx_count: n as u64 + 1,
                rows: n as u64,
                ..Default::default()
            })
            .unwrap();
        }
    }

    /// A Core wallet send from regtest: v2, RBF, anti-fee-sniping locktime one below the block.
    #[test]
    fn analyze_reads_verbose_tx() {
        let input = r#"{
            "hex": "020000000001013179f471ed8a44cd8e4e6772eccd94767593791937e7414c9472bb69ddfcc4390000000000fdffffff0200e1f5050000000016001443f78f9fb859267d13d5d6f67ed6366dc68debaa3f0e102401000000160014e94f1d40dd05446c22f5613c00d6d4130cba225a0247304402203147d621d5df19579f20345272a923b67b3fa618e5efa1a6f5e3ce27ca1f08d002203dec333a36510528e194bcd857e11dde2f1f59be212f629db19f0dc58a53414301210249cc1ee8c732327d4047f8fd8c6688baef5d3c79083a4f8454b69e866d407db765000000",
            "vin": [{"sequence": 4294967293, "prevout": {"generated": false, "height": 101, "value": 50.00000000, "scriptPubKey": {"asm": "", "hex": "001443f78f9fb859267d13d5d6f67ed6366dc68debaa", "type": "witness_v0_keyhash"}}}],
            "txid": "", "hash": "", "size": 0, "vsize": 0, "weight": 0, "version": 2, "locktime": 101, "vout": []
        }"#;
        let analyze = |tx: &str| analyze_verbose(&serde_json::from_str(tx).unwrap(), 102);
        let f = analyze(input).unwrap();
        assert_eq!(
            serde_json::to_value(&f).unwrap(),
            serde_json::json!({
                "version": "2", "seq": "rbf", "lock": "height_delta_1", "sighash": "ALL",
                "family": "p2wpkh", "lowr": "true", "data": "none",
                "input_order": "single", "output_order": "true"
            })
        );

        let no_prevout = input.replace(r#"{"sequence": 4294967293, "prevout": {"generated": false, "height": 101, "value": 50.00000000, "scriptPubKey": {"asm": "", "hex": "001443f78f9fb859267d13d5d6f67ed6366dc68debaa", "type": "witness_v0_keyhash"}}}"#, r#"{"sequence": 4294967293}"#);
        assert!(analyze(&no_prevout).unwrap_err().contains("no prevout"));
        let extra_vin = input.replace(r#""vin": [{"#, r#""vin": [{"sequence": 0}, {"#);
        assert!(analyze(&extra_vin).unwrap_err().contains("2 vin entries"));
    }

    /// bitcoind prints BTC with 8 decimals; values like 0.29 have no exact f64.
    #[test]
    fn btc_values_convert_to_exact_sats() {
        for (btc, sat) in [
            (0.29, 29_000_000),
            (0.00000001, 1),
            (20999999.9769, 2_099_999_997_690_000),
        ] {
            assert_eq!(bitcoin::Amount::from_btc(btc).unwrap().to_sat(), sat);
        }
    }
}
