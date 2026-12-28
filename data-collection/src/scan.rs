//! Scans a Bitcoin Core data directory via libbitcoinkernel into a DuckDB file.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bitcoinkernel::{
    BlockTreeEntry, ChainType, ChainstateManager, ChainstateManagerBuilder, Context,
    ContextBuilder, prelude::*,
};
use clap::{Args, Parser, ValueEnum};
use duckdb::arrow::array::{ArrayRef, BooleanArray, Int32Array};
use duckdb::arrow::datatypes::{DataType, Field, Schema};
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::{Connection, params};

use super::analysis::normalize::{INT_COLUMNS, NormalizedTx};
use super::analysis::{bitcoin_tx_from_bytes, prevouts_from_kernel_coins, schema_ref};
use super::{BlockOutcome, Progress, RowSink, analyze_txs};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliChainType {
    Mainnet,
    Testnet,
    Signet,
    Regtest,
}

impl From<CliChainType> for ChainType {
    fn from(value: CliChainType) -> Self {
        match value {
            CliChainType::Mainnet => ChainType::Mainnet,
            CliChainType::Testnet => ChainType::Testnet,
            CliChainType::Signet => ChainType::Signet,
            CliChainType::Regtest => ChainType::Regtest,
        }
    }
}

/// Rows buffered before a commit. Matches DuckDB's row-group size, since each
/// commit closes the open row group and smaller commits leave them half full.
const COMMIT_ROWS: usize = 122_880;

/// Longest stretch between commits. Early blocks are coinbase-only and write no
/// rows, so the row threshold alone could leave hours of work uncommitted.
const COMMIT_INTERVAL: Duration = Duration::from_secs(60);

/// Where the node's data and the scan file live. Machine paths, so they are
/// passed on every run rather than stored with the scan.
#[derive(Debug, Args)]
struct NodeArgs {
    /// Path to a Bitcoin Core data directory readable by libbitcoinkernel.
    data_dir: String,
    /// DuckDB file holding the scan.
    db: PathBuf,
    /// Optional override for the blocks directory (defaults to `<data_dir>/blocks`).
    #[arg(long)]
    blocks_dir: Option<String>,
}

#[derive(Debug, Parser)]
pub(crate) struct StartArgs {
    #[command(flatten)]
    node: NodeArgs,
    /// How many blocks to scan back from the tip (inclusive of tip).
    /// Omit to scan all the way to genesis.
    #[arg(long, conflicts_with_all = ["start_height", "end_height"])]
    depth: Option<u32>,
    /// Lowest height to scan (inclusive). Defaults to genesis.
    #[arg(long)]
    start_height: Option<u32>,
    /// Highest height to scan (inclusive). Defaults to the tip.
    #[arg(long)]
    end_height: Option<u32>,
    /// Network the data directory belongs to.
    #[arg(long, value_enum, default_value_t = CliChainType::Regtest)]
    chain: CliChainType,
}

#[derive(Debug, Parser)]
pub(crate) struct ResumeArgs {
    #[command(flatten)]
    node: NodeArgs,
}

fn create_context(chain: ChainType) -> Result<Arc<Context>, String> {
    ContextBuilder::new()
        .chain_type(chain)
        .build()
        .map(Arc::new)
        .map_err(|e| format!("failed to build kernel context: {e}"))
}

pub(crate) fn run_start(args: StartArgs) -> Result<(), String> {
    if matches!(args.depth, Some(0)) {
        return Err("depth must be >= 1 (omit --depth to scan to genesis)".into());
    }
    if let (Some(start), Some(end)) = (args.start_height, args.end_height)
        && start > end
    {
        return Err(format!(
            "--start-height {start} is above --end-height {end}"
        ));
    }
    // Checked before spending minutes importing blocks.
    if args.node.db.exists() {
        return Err(already_started(&args.node));
    }

    let context = create_context(args.chain.into())?;
    let chainman = load_chainman(&context, &args.node)?;
    let tip_height = tip_height(&chainman)?;
    let end_height = match args.end_height {
        Some(end) if end as i64 > tip_height as i64 => {
            return Err(format!(
                "--end-height {end} is above the chain tip {tip_height}"
            ));
        }
        Some(end) => end as i32,
        None => tip_height,
    };
    let start_height = match (args.depth, args.start_height) {
        (Some(depth), _) => {
            let chain_len = tip_height as i64 + 1;
            if depth as i64 > chain_len {
                return Err(format!(
                    "--depth {depth} is longer than the chain ({chain_len} blocks)"
                ));
            }
            tip_height - (depth as i32 - 1)
        }
        (None, Some(start)) if start as i64 > end_height as i64 => {
            return Err(format!(
                "--start-height {start} is above the end height {end_height}"
            ));
        }
        (None, Some(start)) => start as i32,
        (None, None) => 0,
    };

    let range = ScanRange {
        chain: args.chain,
        start_height,
        end_height,
    };
    let sink = DuckDbSink::create(&args.node.db, &range, &schema_ref().columns)?;
    walk(
        &chainman,
        end_height,
        start_height,
        Box::new(sink),
        &args.node.db,
    )
}

fn already_started(node: &NodeArgs) -> String {
    format!(
        "{} already holds a scan; continue it with `resume {} {}`",
        node.db.display(),
        node.data_dir,
        node.db.display()
    )
}

pub(crate) fn run_resume(args: ResumeArgs) -> Result<(), String> {
    let (sink, state) = DuckDbSink::open(&args.node.db, &schema_ref().columns)?;

    let context = create_context(state.range.chain.into())?;
    let chainman = load_chainman(&context, &args.node)?;
    let tip_height = tip_height(&chainman)?;
    if tip_height < state.range.end_height {
        return Err(format!(
            "chain tip {tip_height} is below the scan's end height {}",
            state.range.end_height
        ));
    }

    let from = match &state.lowest_done {
        Some((height, hash)) => {
            // A wrong data_dir would silently mix chains; the stored hash catches it.
            let entry = chainman
                .active_chain()
                .at_height(*height as usize)
                .ok_or_else(|| format!("no block at height {height} on this node"))?;
            let node_hash = entry.block_hash().to_string();
            if node_hash != *hash {
                return Err(format!(
                    "block {height} is {node_hash} on this node but {hash} in {}; wrong data_dir?",
                    args.node.db.display()
                ));
            }
            height - 1
        }
        None => state.range.end_height,
    };
    walk(
        &chainman,
        from,
        state.range.start_height,
        Box::new(sink),
        &args.node.db,
    )
}

fn load_chainman(context: &Context, node: &NodeArgs) -> Result<ChainstateManager, String> {
    let blocks_dir = node
        .blocks_dir
        .clone()
        .unwrap_or_else(|| format!("{}/blocks", node.data_dir));
    let chainman = ChainstateManagerBuilder::new(context, &node.data_dir, &blocks_dir)
        .map_err(|e| format!("chainstate manager builder: {e}"))?
        .build()
        .map_err(|e| format!("chainstate manager build: {e}"))?;
    chainman
        .import_blocks()
        .map_err(|e| format!("import_blocks: {e}"))?;
    Ok(chainman)
}

fn tip_height(chainman: &ChainstateManager) -> Result<i32, String> {
    chainman
        .best_entry()
        .map(|tip| tip.height())
        .ok_or_else(|| "no best block entry (empty chain?)".to_string())
}

/// Analyze blocks from `from` down to `to` (both inclusive) into `sink`.
fn walk(
    chainman: &ChainstateManager,
    from: i32,
    to: i32,
    mut sink: Box<dyn RowSink>,
    db: &Path,
) -> Result<(), String> {
    let chain = chainman.active_chain();
    let mut entry = chain
        .at_height(from as usize)
        .ok_or_else(|| format!("no block at height {from} on this node"))?;

    eprintln!(
        "scanning {} block(s) from height {} to {} ({})",
        from - to + 1,
        to,
        from,
        entry.block_hash()
    );

    let total_blocks = (from - to + 1) as u64;
    let mut progress = Progress::new(total_blocks);

    loop {
        let height = entry.height();
        if height < to {
            break;
        }

        let outcome = analyze_block(chainman, &entry, sink.as_mut())?;
        sink.end_block(&outcome)?;
        progress.record(height, &outcome);

        if height == 0 {
            break;
        }
        entry = match entry.prev() {
            Some(prev) => prev,
            None => break,
        };
    }

    let rows = sink.finish()?;
    progress.finish();
    eprintln!("wrote {} ({rows} rows)", db.display());
    Ok(())
}

/// The heights a scan covers, fixed when it starts.
#[derive(Debug, Clone, Copy)]
struct ScanRange {
    chain: CliChainType,
    start_height: i32,
    end_height: i32,
}

/// What a resume needs from an existing scan file.
#[derive(Debug)]
struct ResumeState {
    range: ScanRange,
    /// Lowest done block and its hash; `None` if no block was committed yet.
    lowest_done: Option<(i32, String)>,
}

/// Column-major staging buffer for the next `txs` commit.
struct RowBuffer {
    block_height: Vec<i32>,
    tx_index: Vec<i32>,
    int_names: Vec<String>,
    int_cols: Vec<Vec<i32>>,
    bool_names: Vec<String>,
    bool_cols: Vec<Vec<bool>>,
}

impl RowBuffer {
    fn new(columns: &[String]) -> Self {
        let (int_names, bool_names): (Vec<String>, Vec<String>) = columns
            .iter()
            .cloned()
            .partition(|name| INT_COLUMNS.contains(&name.as_str()));
        let int_cols = vec![Vec::new(); int_names.len()];
        let bool_cols = vec![Vec::new(); bool_names.len()];
        Self {
            block_height: Vec::new(),
            tx_index: Vec::new(),
            int_names,
            int_cols,
            bool_names,
            bool_cols,
        }
    }

    fn len(&self) -> usize {
        self.block_height.len()
    }

    /// `txs` columns as (name, DuckDB type), in table order.
    ///
    /// The appender maps record-batch columns by position, so this order must
    /// match [`RowBuffer::take_batch`].
    fn sql_columns(&self) -> Vec<(String, &'static str)> {
        let mut cols = vec![
            ("block_height".to_string(), "INTEGER"),
            ("tx_index".to_string(), "INTEGER"),
        ];
        cols.extend(self.int_names.iter().map(|n| (n.clone(), "INTEGER")));
        cols.extend(self.bool_names.iter().map(|n| (n.clone(), "BOOLEAN")));
        cols
    }

    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String> {
        if norm.x.len() != columns.len() {
            return Err(format!(
                "feature width {} != schema {}",
                norm.x.len(),
                columns.len()
            ));
        }
        self.block_height.push(norm.block_height);
        self.tx_index.push(tx_index);

        let (mut int_i, mut bool_i) = (0, 0);
        for (name, value) in columns.iter().zip(norm.x.iter()) {
            if INT_COLUMNS.contains(&name.as_str()) {
                self.int_cols[int_i].push(*value as i32);
                int_i += 1;
            } else {
                self.bool_cols[bool_i].push(*value != 0.0);
                bool_i += 1;
            }
        }
        Ok(())
    }

    /// Drain the buffered rows into a record batch, leaving the buffer empty and reusable.
    fn take_batch(&mut self) -> Result<RecordBatch, String> {
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(Int32Array::from(std::mem::take(&mut self.block_height))),
            Arc::new(Int32Array::from(std::mem::take(&mut self.tx_index))),
        ];
        for values in &mut self.int_cols {
            arrays.push(Arc::new(Int32Array::from(std::mem::take(values))));
        }
        for values in &mut self.bool_cols {
            arrays.push(Arc::new(BooleanArray::from(std::mem::take(values))));
        }
        let fields: Vec<Field> = self
            .sql_columns()
            .into_iter()
            .map(|(name, ty)| {
                let ty = if ty == "BOOLEAN" {
                    DataType::Boolean
                } else {
                    DataType::Int32
                };
                Field::new(name, ty, false)
            })
            .collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays)
            .map_err(|e| format!("record batch: {e}"))
    }
}

/// Writes a scan to a DuckDB file, committing whole blocks at a time.
///
/// A block's `blocks` row commits in the same transaction as its `txs` rows, so
/// a block is done exactly when its rows are durable, and a killed run loses
/// only the uncommitted tail.
struct DuckDbSink {
    conn: Connection,
    rows: RowBuffer,
    blocks: Vec<BlockOutcome>,
    commit_rows: usize,
    last_commit: Instant,
    written: u64,
}

/// Quote a column name; some features contain `|`.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl DuckDbSink {
    /// Create `path` holding a new, empty scan over `range`.
    fn create(path: &Path, range: &ScanRange, columns: &[String]) -> Result<Self, String> {
        if path.exists() {
            return Err(format!("{} already exists", path.display()));
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let rows = RowBuffer::new(columns);
        let txs_columns = rows
            .sql_columns()
            .iter()
            .map(|(name, ty)| format!("{} {ty} NOT NULL", ident(name)))
            .collect::<Vec<_>>()
            .join(", ");
        let chain = range
            .chain
            .to_possible_value()
            .expect("chain variants are not skipped");
        // The scan row commits on its own, so a run killed before its first
        // block commit still leaves a resumable file.
        conn.execute_batch(&format!(
            "BEGIN;
             CREATE TABLE scan (
                 chain VARCHAR NOT NULL,
                 start_height INTEGER NOT NULL,
                 end_height INTEGER NOT NULL,
                 duckdb_version VARCHAR NOT NULL,
                 started_at TIMESTAMPTZ NOT NULL DEFAULT current_timestamp
             );
             CREATE TABLE blocks (
                 height INTEGER NOT NULL,
                 hash VARCHAR NOT NULL,
                 tx_count INTEGER NOT NULL,
                 \"rows\" INTEGER NOT NULL,
                 skipped INTEGER NOT NULL
             );
             CREATE TABLE txs ({txs_columns});
             INSERT INTO scan (chain, start_height, end_height, duckdb_version)
                 VALUES ('{}', {}, {}, version());
             COMMIT;",
            chain.get_name(),
            range.start_height,
            range.end_height
        ))
        .map_err(|e| format!("create tables: {e}"))?;
        Ok(Self::with(conn, rows))
    }

    /// Open the unfinished scan in `path` for resuming.
    ///
    /// Refuses a file whose `txs` columns differ from `columns`, whose done
    /// blocks are not one contiguous run down from the end height, or whose
    /// scan is already complete.
    fn open(path: &Path, columns: &[String]) -> Result<(Self, ResumeState), String> {
        // `Connection::open` would silently create a fresh file.
        if !path.exists() {
            return Err(format!(
                "{} does not exist; start a scan with `start`",
                path.display()
            ));
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let rows = RowBuffer::new(columns);

        let (chain, start_height, end_height): (String, i32, i32) = conn
            .query_row(
                "SELECT chain, start_height, end_height FROM scan",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| format!("read scan: {e}"))?;
        let chain = CliChainType::from_str(&chain, false)
            .map_err(|e| format!("stored chain {chain:?}: {e}"))?;
        let range = ScanRange {
            chain,
            start_height,
            end_height,
        };

        let mut stmt = conn
            .prepare(
                "SELECT column_name, data_type FROM information_schema.columns
                 WHERE table_name = 'txs' ORDER BY ordinal_position",
            )
            .map_err(|e| format!("read txs columns: {e}"))?;
        let stored: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|it| it.collect())
            .map_err(|e| format!("read txs columns: {e}"))?;
        drop(stmt);
        let expected = rows.sql_columns();
        let same = stored.len() == expected.len()
            && stored
                .iter()
                .zip(&expected)
                .all(|((name, ty), (want_name, want_ty))| name == want_name && ty == want_ty);
        if !same {
            return Err(format!(
                "{} was written with a different feature schema ({} columns, this binary has {}); start a new scan file",
                path.display(),
                stored.len(),
                expected.len()
            ));
        }

        let (min, max, count, distinct): (Option<i32>, Option<i32>, i64, i64) = conn
            .query_row(
                "SELECT min(height), max(height), count(*), count(DISTINCT height) FROM blocks",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(|e| format!("read blocks: {e}"))?;
        let lowest_done = match (min, max) {
            (Some(min), Some(max)) => {
                let contiguous = max == end_height
                    && count == distinct
                    && count == (end_height - min + 1) as i64;
                if !contiguous {
                    return Err(format!(
                        "{}: done blocks are not one contiguous run down from height {end_height}",
                        path.display()
                    ));
                }
                if min == start_height {
                    return Err(format!("{}: scan is already complete", path.display()));
                }
                let hash: String = conn
                    .query_row("SELECT hash FROM blocks WHERE height = ?", [min], |r| {
                        r.get(0)
                    })
                    .map_err(|e| format!("read block {min}: {e}"))?;
                Some((min, hash))
            }
            _ => None,
        };

        Ok((Self::with(conn, rows), ResumeState { range, lowest_done }))
    }

    fn with(conn: Connection, rows: RowBuffer) -> Self {
        Self {
            conn,
            rows,
            blocks: Vec::new(),
            commit_rows: COMMIT_ROWS,
            last_commit: Instant::now(),
            written: 0,
        }
    }

    /// Commit buffered rows together with the blocks they came from.
    fn commit(&mut self) -> Result<(), String> {
        if self.blocks.is_empty() {
            return Ok(());
        }
        let n = self.rows.len();
        let batch = self.rows.take_batch()?;
        // On error the transaction stays open and is discarded when the
        // connection drops, so a failed commit leaves nothing behind.
        self.conn
            .execute_batch("BEGIN")
            .map_err(|e| format!("begin: {e}"))?;
        {
            let mut txs = self
                .conn
                .appender("txs")
                .map_err(|e| format!("txs appender: {e}"))?;
            if n > 0 {
                txs.append_record_batch(batch)
                    .map_err(|e| format!("append txs: {e}"))?;
            }
            // Drop discards flush errors, so flush explicitly.
            txs.flush().map_err(|e| format!("flush txs: {e}"))?;

            let mut blocks = self
                .conn
                .appender("blocks")
                .map_err(|e| format!("blocks appender: {e}"))?;
            for b in self.blocks.drain(..) {
                blocks
                    .append_row(params![
                        b.height,
                        b.hash,
                        b.tx_count as i32,
                        b.rows as i32,
                        b.skipped as i32
                    ])
                    .map_err(|e| format!("append block {}: {e}", b.height))?;
            }
            blocks.flush().map_err(|e| format!("flush blocks: {e}"))?;
        }
        self.conn
            .execute_batch("COMMIT")
            .map_err(|e| format!("commit: {e}"))?;
        self.written += n as u64;
        self.last_commit = Instant::now();
        Ok(())
    }
}

impl RowSink for DuckDbSink {
    fn push(
        &mut self,
        tx_index: i32,
        norm: &NormalizedTx,
        columns: &[String],
    ) -> Result<(), String> {
        self.rows.push(tx_index, norm, columns)
    }

    fn end_block(&mut self, block: &BlockOutcome) -> Result<(), String> {
        self.blocks.push(block.clone());
        if self.rows.len() >= self.commit_rows || self.last_commit.elapsed() >= COMMIT_INTERVAL {
            self.commit()?;
        }
        Ok(())
    }

    /// Commit the tail and checkpoint, leaving a single file with no WAL.
    fn finish(mut self: Box<Self>) -> Result<u64, String> {
        self.commit()?;
        self.conn
            .execute_batch("CHECKPOINT")
            .map_err(|e| format!("checkpoint: {e}"))?;
        Ok(self.written)
    }
}

fn analyze_block(
    chainman: &ChainstateManager,
    entry: &BlockTreeEntry<'_>,
    sink: &mut dyn RowSink,
) -> Result<BlockOutcome, String> {
    let height = entry.height();
    let block_hash = entry.block_hash().to_string();
    let block = chainman
        .read_block_data(entry)
        .map_err(|e| format!("read_block_data at {height}: {e}"))?;

    let spent = if height == 0 {
        None
    } else {
        Some(
            chainman
                .read_spent_outputs(entry)
                .map_err(|e| format!("read_spent_outputs at {height}: {e}"))?,
        )
    };

    let mut txs = Vec::with_capacity(block.transaction_count());
    for (tx_index, kernel_tx) in block.transactions().enumerate() {
        let bytes = kernel_tx
            .consensus_encode()
            .map_err(|e| format!("tx encode {block_hash}:{tx_index}: {e}"))?;
        let tx = bitcoin_tx_from_bytes(&bytes)?;
        txs.push(tx);
    }

    // Kernel handles are FFI-bound and not `Send`, so prevouts are pulled out
    // here, on this thread, before any parallel work starts.
    let mut prevouts: Vec<Vec<bitcoin::TxOut>> = Vec::with_capacity(txs.len());
    for (tx_index, tx) in txs.iter().enumerate() {
        if tx.is_coinbase() {
            prevouts.push(Vec::new());
            continue;
        }
        let spent = spent
            .as_ref()
            .ok_or_else(|| format!("missing spent outputs for non-genesis block {height}"))?;
        let spent_index = tx_index
            .checked_sub(1)
            .ok_or_else(|| format!("non-coinbase tx at index 0 in block {height}"))?;
        let tx_spent = spent
            .transaction_spent_outputs(spent_index)
            .map_err(|e| format!("tx spent outputs {block_hash}:{tx_index}: {e}"))?;

        let coin_pairs: Vec<(i64, Vec<u8>)> = tx_spent
            .coins()
            .map(|coin| {
                let out = coin.output();
                (out.value(), out.script_pubkey().to_bytes())
            })
            .collect();

        if coin_pairs.len() != tx.input.len() {
            return Err(format!(
                "prevout count mismatch at {block_hash}:{tx_index}: {} coins vs {} inputs",
                coin_pairs.len(),
                tx.input.len()
            ));
        }
        prevouts.push(prevouts_from_kernel_coins(coin_pairs)?);
    }

    analyze_txs(height, block_hash, &txs, &prevouts, sink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{db_path, feed, rows_in};

    fn range(start_height: i32, end_height: i32) -> ScanRange {
        ScanRange {
            chain: CliChainType::Regtest,
            start_height,
            end_height,
        }
    }

    fn count(path: &Path, sql: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    /// A scan killed after a few commits and resumed must equal one that ran straight through.
    #[test]
    fn resume_matches_uninterrupted_run() {
        let columns = &schema_ref().columns;
        let whole = db_path("whole");
        let mut sink = DuckDbSink::create(&whole, &range(0, 20), columns).unwrap();
        feed(&mut sink, 20, 0);
        Box::new(sink).finish().unwrap();

        let split = db_path("split");
        let mut sink = DuckDbSink::create(&split, &range(0, 20), columns).unwrap();
        sink.commit_rows = 4;
        feed(&mut sink, 20, 9);
        drop(sink); // killed: the uncommitted tail is lost

        let (mut sink, state) = DuckDbSink::open(&split, columns).unwrap();
        let (lowest, hash) = state.lowest_done.expect("some blocks committed");
        assert!(
            lowest > 9,
            "the tail after the last commit must not be done"
        );
        assert_eq!(hash, format!("hash{lowest}"));
        feed(&mut sink, lowest - 1, 0);
        Box::new(sink).finish().unwrap();

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS a (READ_ONLY); ATTACH '{}' AS b (READ_ONLY);",
            whole.display(),
            split.display()
        ))
        .unwrap();
        for table in ["txs", "blocks"] {
            let diff: i64 = conn
                .query_row(
                    &format!(
                        "SELECT (SELECT count(*) FROM (FROM a.{table} EXCEPT ALL FROM b.{table}))
                              + (SELECT count(*) FROM (FROM b.{table} EXCEPT ALL FROM a.{table}))"
                    ),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(diff, 0, "{table} differs after resume");
        }
        let rows: i64 = (0..=20).map(|h| rows_in(h) as i64).sum();
        assert_eq!(count(&split, "SELECT count(*) FROM txs"), rows);
    }

    /// Rows and blocks pushed after the last commit leave no trace when the run dies.
    #[test]
    fn uncommitted_batch_leaves_nothing() {
        let columns = &schema_ref().columns;
        let path = db_path("uncommitted");
        let mut sink = DuckDbSink::create(&path, &range(0, 10), columns).unwrap();
        feed(&mut sink, 10, 0);
        drop(sink);

        assert_eq!(count(&path, "SELECT count(*) FROM txs"), 0);
        assert_eq!(count(&path, "SELECT count(*) FROM blocks"), 0);
        // With nothing committed, resume restarts at the end height.
        let (_, state) = DuckDbSink::open(&path, columns).unwrap();
        assert!(state.lowest_done.is_none());
        assert_eq!(state.range.end_height, 10);
    }

    /// Blocks that write no rows still count as done.
    #[test]
    fn zero_row_blocks_are_done() {
        let columns = &schema_ref().columns;
        let path = db_path("zero_rows");
        let mut sink = DuckDbSink::create(&path, &range(0, 5), columns).unwrap();
        for height in (0..=5).rev() {
            sink.end_block(&BlockOutcome {
                height,
                hash: format!("hash{height}"),
                tx_count: 1,
                ..Default::default()
            })
            .unwrap();
        }
        assert_eq!(Box::new(sink).finish().unwrap(), 0);
        assert_eq!(count(&path, "SELECT count(*) FROM blocks"), 6);
        assert_eq!(count(&path, "SELECT count(*) FROM txs"), 0);
    }

    #[test]
    fn start_refuses_existing_file() {
        let columns = &schema_ref().columns;
        let path = db_path("exists");
        Box::new(DuckDbSink::create(&path, &range(0, 1), columns).unwrap())
            .finish()
            .unwrap();
        let err = DuckDbSink::create(&path, &range(0, 1), columns)
            .err()
            .unwrap();
        assert!(err.contains("already exists"), "{err}");
    }

    fn open_err(path: &Path) -> String {
        DuckDbSink::open(path, &schema_ref().columns).err().unwrap()
    }

    #[test]
    fn resume_refuses_missing_file() {
        assert!(open_err(&db_path("missing")).contains("does not exist"));
    }

    #[test]
    fn resume_refuses_complete_scan() {
        let columns = &schema_ref().columns;
        let path = db_path("complete");
        let mut sink = DuckDbSink::create(&path, &range(0, 5), columns).unwrap();
        feed(&mut sink, 5, 0);
        Box::new(sink).finish().unwrap();
        assert!(open_err(&path).contains("already complete"));
    }

    #[test]
    fn resume_refuses_schema_drift() {
        let columns = &schema_ref().columns;
        let path = db_path("drift");
        drop(DuckDbSink::create(&path, &range(0, 5), columns).unwrap());
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE txs DROP COLUMN fp_version")
            .unwrap();
        assert!(open_err(&path).contains("different feature schema"));
    }

    #[test]
    fn resume_refuses_gap_in_done_blocks() {
        let columns = &schema_ref().columns;
        let path = db_path("gap");
        let mut sink = DuckDbSink::create(&path, &range(0, 10), columns).unwrap();
        feed(&mut sink, 10, 5);
        Box::new(sink).finish().unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch("DELETE FROM blocks WHERE height = 7")
            .unwrap();
        assert!(open_err(&path).contains("not one contiguous run"));
    }
}
