//! Live end-to-end test for Hydra's ephemeral-rollup crank.
//!
//! Unlike the in-process `tests/ephemeral` suite (which drives MagicSVM), this
//! boots the *real* three-process stack and asserts the cranker keeps a handful
//! of ephemeral cranks firing on schedule. Two scenarios cover both discovery
//! paths: cranks created **before** the cranker starts (its bootstrap
//! `getProgramAccounts` scan) and **after** (live `programSubscribe`
//! notifications, with the bootstrap proven empty first).
//!
//! ```text
//!   mb-test-validator  ── base L1 (delegation + magic programs preloaded),
//!                          hydra(ephemeral) + noop loaded at genesis
//!         ▲  clones programs/accounts on demand
//!         │
//!   ephemeral-validator ── the rollup; hosts the ephemeral crank accounts
//!         ▲  RPC + WS (slotSubscribe / programSubscribe)
//!         │
//!   hydra-cranker       ── watches the rollup, fires `Trigger` every interval
//! ```
//!
//! Execution progress is observed via `logsSubscribe` on the noop program: each
//! crank passes a distinct `u64` id in the scheduled noop's instruction data,
//! and the noop logs `noop-fired:<id>` when it runs. That mirrors how the
//! cranker itself learns about cranks (bootstrap / `programSubscribe`) and
//! fires on slot ticks — the test never polls crank account `executed`.
//!
//! ## Prerequisites
//!
//! Binaries on `PATH` (installed via the `@magicblock-labs/ephemeral-validator`
//! npm package): `mb-test-validator`, `ephemeral-validator`. And the two
//! prebuilt on-chain `.so`s (the rollup clones them from the base):
//!
//! ```sh
//! # from the hydra workspace root
//! cargo build-sbf --manifest-path programs/hydra-ephemeral/Cargo.toml # target/deploy/hydra_ephemeral.so
//! cargo build-sbf --manifest-path tests/programs/noop/Cargo.toml      # target/deploy/hydra_noop.so
//! ```
//!
//! The `hydra-cranker` binary is built automatically by the test (see
//! `build_cranker`); it selects the ephemeral program at runtime via
//! `--ephemeral`. Then, from this crate:
//!
//! ```sh
//! cargo test -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The test is `#[ignore]` by default: it spawns external validators, binds
//! local ports, and takes ~10–15s, so it should not run in a plain `cargo test`.

use std::fs;
use std::io::ErrorKind;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::RecvTimeoutError;
use hydra_api::consts::ephemeral::CRANKER_REWARD;
use hydra_api::instruction::{self as ix, ScheduledIx};
use hydra_api::instruction::{
    ephemeral::{self as eph},
    CreateArgs,
};
use solana_client::pubsub_client::PubsubLogsClientSubscription;
use solana_client::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_message::Message;
use solana_pubkey::Pubkey;
use solana_pubsub_client::pubsub_client::PubsubClient;
use solana_rpc_client_api::config::{RpcTransactionLogsConfig, RpcTransactionLogsFilter};
use solana_signer::Signer;
use solana_system_interface::instruction as system_instruction;
use solana_transaction::Transaction;

// --- Topology ---------------------------------------------------------------

/// Base L1 JSON-RPC port. solana-test-validator serves PubSub on `PORT + 1`.
const BASE_RPC_PORT: u16 = 7101;
const BASE_WS_PORT: u16 = BASE_RPC_PORT + 1;
/// Faucet port, and the range the validator draws gossip/TPU/etc. from. Pinned
/// for the same reason as the RPC ports: the defaults (9900 faucet, 8000
/// gossip) collide with any other `mb-test-validator`/`solana-test-validator` a
/// developer happens to be running, and the collision surfaces only as an
/// opaque "base did not become healthy" — the real cause is buried in the
/// ledger's own `validator.log`.
const BASE_FAUCET_PORT: u16 = BASE_RPC_PORT + 2;
const BASE_GOSSIP_PORT: u16 = BASE_RPC_PORT + 3;
const BASE_DYNAMIC_PORT_RANGE: &str = "7110-7140";
/// Ephemeral rollup RPC port. The rollup serves its WebSocket on `RPC + 1`,
/// unlike the cranker's default same-port `http→ws` derivation, so both the
/// cranker and this test's log watcher are given an explicit WS URL.
const ER_RPC_PORT: u16 = 7799;
const ER_WS_PORT: u16 = ER_RPC_PORT + 1;

/// CI runs these ignored tests back-to-back on fixed ports. If a validator
/// wrapper leaves its real child outside our process group, sweep only these
/// e2e process names before the next scenario starts.
const STACK_PROCESS_PATTERN: &str = "[m]b-test-validator|[e]phemeral-validator|[h]ydra-cranker";

/// The bundled noop program, at the canonical address the mollusk suite uses
/// (`program-id` in `tests/programs/noop/Cargo.toml`); `--bpf-program` loads it
/// there at genesis. Scheduled cranks point at it; it ignores accounts and data.
const NOOP_ID: &str = "4sdZFwGE7TkQCJVpfggvfy2ZwGNCfF6hAMJYjZU5HpZG";

const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

// --- Crank parameters -------------------------------------------------------

/// How many cranks to create and watch.
const NUM_CRANKS: usize = 10;
/// Slots between executions. Small so the test stays quick; the rollup runs at
/// ~50 ms/slot, so this is a few seconds per fire.
const INTERVAL_SLOTS: u64 = 1;
/// Executions each crank must reach before the test passes. Proving the crank
/// fires *repeatedly* (not just once) is the point.
const TARGET_EXECUTIONS: u64 = 3;

/// Prefix emitted by [`tests/programs/noop`] when the scheduled ix carries an
/// 8-byte LE crank id in its instruction data.
const NOOP_FIRED_PREFIX: &str = "noop-fired:";

/// Rollup slot time (~50 ms). The e2e crate does not enable `hydra-api/ephemeral`,
/// so `SLOT_FREQUENCY_MS` from that crate reflects base-layer timing.
const ROLLUP_SLOT_MS: u64 = 50;

/// Overall wall-clock budget for all cranks to reach `TARGET_EXECUTIONS`,
/// measured from the moment the last of the stack is up and the cranks exist
/// (see [`LogFireWatcher::wait_until`]), never from process startup. Derived
/// from rollup slot timing (not base-layer `SLOT_FREQUENCY_MS`).
const EXEC_DEADLINE: Duration =
    Duration::from_millis(ROLLUP_SLOT_MS * INTERVAL_SLOTS * TARGET_EXECUTIONS * 100);

// --- The tests ---------------------------------------------------------------

/// When the cranks are created relative to the cranker starting.
#[derive(Clone, Copy, PartialEq)]
enum CreateOrder {
    /// Cranks exist before the cranker boots — picked up by its bootstrap
    /// `getProgramAccounts` scan.
    BeforeCranker,
    /// Cranks are created after the cranker is already running with an empty
    /// cache — picked up via live `programSubscribe` notifications.
    AfterCranker,
    /// No cranks at all: the cranker keypair is left unfunded, so it cannot pay
    /// for its own delegation, and is expected to refuse to start.
    CrankerCannotDelegate,
    /// Create/cancel through both MagicBlock programs in every pairing, then
    /// let the cranker close cranks created through either one.
    MagicProgramCompat,
}

// Both tests bind the same fixed local ports and spawn validators, so they must
// not run concurrently. cargo runs tests in a binary on multiple threads, so a
// process-wide lock serializes them (recovering from a poisoned lock if one
// test panics).
static STACK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Cranks created *before* the cranker starts → discovered by its bootstrap scan.
#[test]
#[ignore = "spawns live validators + cranker; run with --ignored"]
fn ephemeral_cranks_fire_on_schedule() {
    run_scenario(CreateOrder::BeforeCranker);
}

/// Cranks created *after* the cranker starts → discovered via `programSubscribe`.
#[test]
#[ignore = "spawns live validators + cranker; run with --ignored"]
fn cranker_catches_cranks_created_after_start() {
    run_scenario(CreateOrder::AfterCranker);
}

/// A cranker that cannot get itself delegated exits at startup instead of
/// running. Without the guard it would look healthy while every trigger
/// reverted `InvalidAccountForFee`.
#[test]
#[ignore = "spawns live validators + cranker; run with --ignored"]
fn cranker_refuses_to_start_when_not_delegated() {
    run_scenario(CreateOrder::CrankerCannotDelegate);
}

/// The ephemeral program works with both MagicBlock programs on a real rollup:
/// the Magic Account program (`EphSystem…`, the builders' default) and the
/// legacy Magic program (`Magic111…`, what clients built against older
/// `hydra-api` releases pass). Cranks created through one can be cancelled or
/// closed through the other, and any other program is rejected.
#[test]
#[ignore = "spawns live validators + cranker; run with --ignored"]
fn ephemeral_cranks_work_with_both_magic_programs() {
    run_scenario(CreateOrder::MagicProgramCompat);
}

fn run_scenario(order: CreateOrder) {
    let _guard = STACK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    cleanup_leftover_stack_processes();
    wait_for_ports_free(Duration::from_secs(5)).expect("e2e ports available");
    let tmp = TempDir::new().expect("temp dir");
    let mut stack = Stack {
        children: Vec::new(),
        tmp,
    };
    let result = body(&mut stack, order);
    if let Err(ref e) = result {
        eprintln!("\n[stack] FAILED: {e:#}\n[stack] dumping validator/cranker logs:");
        for f in ["base.log", "er.log", "cranker.log"] {
            dump_log(stack.tmp.path(), f);
        }
    }
    // Tear the stack down (and delete the temp dir) *before* asserting, so a
    // panic never leaks child processes.
    drop(stack);
    cleanup_leftover_stack_processes();
    let ports = wait_for_ports_free(Duration::from_secs(5));
    // The scenario's own failure is the interesting one, so it panics first.
    result.expect("e2e ephemeral crank test");
    ports.expect("e2e ports released");
}

fn body(stack: &mut Stack, order: CreateOrder) -> Result<()> {
    let tmp = stack.tmp.path().to_path_buf();

    // Resolve build artifacts up front so a missing prerequisite fails fast.
    let hydra_so = artifact("target/deploy/hydra_ephemeral.so")?;
    let noop_so = artifact("target/deploy/hydra_noop.so")?;
    // The cranker MUST be the `ephemeral` build (it targets the `eHyd…` program
    // and skips the lamport-funding checks). A plain `cargo build -p
    // hydra-cranker` overwrites the same path with the base-program build, so we
    // (re)build the ephemeral variant here to guarantee the right binary.
    let cranker_bin = build_cranker()?;
    let hydra_id = ix::EPHEMERAL_PROGRAM_ID.to_string();
    let noop_id = Pubkey::from_str(NOOP_ID).unwrap();

    // `sponsor` is delegated (signs CreateEphemeral, pays rent); `fee_payer` is
    // a plain system wallet that covers tx fees (the delegated sponsor can't be
    // a fee payer); `cranker` submits the triggers *and* is credited their
    // `CRANKER_REWARD`, so it too must be delegated.
    let sponsor = Keypair::new();
    let fee_payer = Keypair::new();
    let cranker = Keypair::new();
    let cranker_kp_path = write_keypair(&tmp, "cranker.json", &cranker)?;

    // 1. Base L1: delegation/magic programs come preloaded by mb-test-validator;
    //    we add hydra(ephemeral) + noop at genesis so the rollup can clone them.
    eprintln!("[stack] starting mb-test-validator on :{BASE_RPC_PORT}");
    let base = spawn(
        "mb-test-validator",
        &[
            "--reset",
            "--quiet",
            "--ledger",
            tmp.join("base-ledger").to_str().unwrap(),
            "--rpc-port",
            &BASE_RPC_PORT.to_string(),
            "--faucet-port",
            &BASE_FAUCET_PORT.to_string(),
            "--gossip-port",
            &BASE_GOSSIP_PORT.to_string(),
            "--dynamic-port-range",
            BASE_DYNAMIC_PORT_RANGE,
            "--bind-address",
            "127.0.0.1",
            "--bpf-program",
            &hydra_id,
            hydra_so.to_str().unwrap(),
            "--bpf-program",
            NOOP_ID,
            noop_so.to_str().unwrap(),
        ],
        fs::File::create(tmp.join("base.log"))?,
        &[],
    )?;
    stack.push("mb-test-validator", base);

    let base_rpc = RpcClient::new_with_commitment(
        format!("http://127.0.0.1:{BASE_RPC_PORT}"),
        CommitmentConfig::confirmed(),
    );
    wait_for_rpc(&base_rpc, "base", Duration::from_secs(10))?;

    // 2. Fund the three keypairs on the base, then delegate the sponsor and the
    //    cranker so the rollup will let their own lamports change: the sponsor
    //    pays the vault rent inside CreateEphemeral, and the cranker is credited
    //    each trigger's CRANKER_REWARD (a fee-payer write the rollup only allows
    //    for a delegated account). The fee_payer stays a plain system wallet.
    airdrop(&base_rpc, &sponsor.pubkey(), 100 * LAMPORTS_PER_SOL)?;
    airdrop(&base_rpc, &fee_payer.pubkey(), 10 * LAMPORTS_PER_SOL)?;
    // The `CrankerCannotDelegate` scenario leaves the cranker broke: it cannot
    // fund the delegation PDAs, which is the condition under test.
    if order != CreateOrder::CrankerCannotDelegate {
        airdrop(&base_rpc, &cranker.pubkey(), 10 * LAMPORTS_PER_SOL)?;
    }
    delegate(&base_rpc, &sponsor, &fee_payer)?;
    // The cranker is deliberately left undelegated: it delegates itself at
    // startup, paying for it out of its own balance, and these tests are what
    // prove that path works.
    eprintln!(
        "[stack] funded sponsor {} (delegated) and cranker {} (self-delegates) (fee_payer {})",
        sponsor.pubkey(),
        cranker.pubkey(),
        fee_payer.pubkey()
    );

    // 3. Ephemeral rollup, syncing against the base. It clones the sponsor (as a
    //    delegated account), the hydra + noop programs, and the magic vault on
    //    demand from the base.
    eprintln!("[stack] starting ephemeral-validator on :{ER_RPC_PORT}");
    let er_args = ephemeral_validator_args(&tmp)?;
    let er = spawn(
        "ephemeral-validator",
        &er_args.iter().map(String::as_str).collect::<Vec<_>>(),
        fs::File::create(tmp.join("er.log"))?,
        &[("RUST_LOG", "warn")],
    )?;
    stack.push("ephemeral-validator", er);

    let er_rpc = RpcClient::new_with_commitment(
        format!("http://127.0.0.1:{ER_RPC_PORT}"),
        CommitmentConfig::confirmed(),
    );
    wait_for_rpc(&er_rpc, "rollup", Duration::from_secs(10))?;
    // Give the rollup's remote-account-provider WS pool a moment to warm up
    // before we make it clone accounts from the base.
    std::thread::sleep(Duration::from_secs(3));

    // The undelegated-cranker scenario needs no cranks and no log watcher: the
    // cranker must refuse to start at all.
    if order == CreateOrder::CrankerCannotDelegate {
        return assert_cranker_exits_undelegated(&cranker_bin, &cranker_kp_path, &tmp);
    }
    if order == CreateOrder::MagicProgramCompat {
        magic_program_compat(&er_rpc, &sponsor, &fee_payer, noop_id)?;
        return cranker_closes_cranks_from_both_magic_programs(
            stack,
            &er_rpc,
            &base_rpc,
            &sponsor,
            &fee_payer,
            &cranker,
            noop_id,
            &cranker_bin,
            &cranker_kp_path,
            &tmp,
        );
    }

    // Subscribe to noop execution logs before any crank can fire so we never
    // miss an early trigger while the cranker is still bootstrapping.
    let log_watcher = LogFireWatcher::spawn(noop_id)?;

    // 4. Create the cranks and start the cranker, in the order this scenario
    //    exercises. `BeforeCranker` is the bootstrap path; `AfterCranker` is the
    //    live `programSubscribe` path (the cranker boots with an empty cache and
    //    must catch the new cranks from notifications).
    let cranks = match order {
        CreateOrder::BeforeCranker => {
            let cranks = create_cranks(&sponsor, &fee_payer, noop_id)?;
            for crank in &cranks {
                assert_crank_exists(&er_rpc, crank)?;
            }
            spawn_cranker(stack, &cranker_bin, &cranker_kp_path, &tmp)?;
            cranks
        }
        CreateOrder::AfterCranker => {
            spawn_cranker(stack, &cranker_bin, &cranker_kp_path, &tmp)?;
            assert_cranker_watching_empty(&tmp)?;
            eprintln!("[stack] cranker is up with an empty cache; creating cranks now");
            create_cranks(&sponsor, &fee_payer, noop_id)?
        }
        // Returned above, before the log watcher was even created.
        CreateOrder::CrankerCannotDelegate | CreateOrder::MagicProgramCompat => unreachable!(),
    };

    // 6. Wait until every crank has fired enough times. Each scheduled noop
    //    carries a distinct id in its ix data; the noop program logs
    //    `noop-fired:<id>` and the watcher attributes fires from those notifications.
    let watch = log_watcher.wait_until(EXEC_DEADLINE)?;
    drop(log_watcher);

    // 7. Report + assert.
    let mut failures = Vec::new();
    for (i, fires) in watch.fires.iter().enumerate() {
        eprintln!("[result] crank {i} ({}): fires={fires:?}", cranks[i]);

        let executed = fires.iter().filter(|fire| fire.is_some()).count();
        if executed < TARGET_EXECUTIONS as usize {
            failures.push(format!(
                "crank {i} only fired {executed}/{TARGET_EXECUTIONS} times within {EXEC_DEADLINE:?}"
            ));
        }
    }
    if !failures.is_empty() {
        bail!(
            "{} crank(s) failed to keep schedule:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    eprintln!("[stack] all {NUM_CRANKS} cranks fired ≥{TARGET_EXECUTIONS}× on schedule");

    // 8. Shut the cranker down on its own, with both validators still up, and
    //    confirm it released the delegation it took at startup. The rollup only
    //    *schedules* the commit+undelegate, so the base layer takes a few slots
    //    to show the account back under its original owner.
    stack.stop("hydra-cranker");
    wait_until_undelegated(&base_rpc, &cranker.pubkey(), Duration::from_secs(30))?;
    eprintln!("[stack] cranker undelegated itself on shutdown");

    Ok(())
}

/// Command line for the rollup, for whichever `ephemeral-validator` is on `PATH`.
///
/// Before 2.0 everything is a flag. From 2.0 the CLI only takes `--remotes` /
/// `--listen`; storage and reset move to a TOML config (the lifecycle flag is
/// gone, the validator is always ephemeral), so one is written into `tmp`.
/// Both keep the default identity (`er_validator_identity`) and serve the
/// WebSocket on `--listen` port + 1.
fn ephemeral_validator_args(tmp: &Path) -> Result<Vec<String>> {
    let major = ephemeral_validator_major_version()?;
    let storage = tmp.join("er-storage");
    let mut args: Vec<String> = Vec::new();
    if major >= 2 {
        let config = tmp.join("er.toml");
        fs::write(
            &config,
            format!(
                "[ledger]\nreset = true\n\n\
                 [engine.ledger]\ndirectory = {:?}\n\n\
                 [engine.accountsdb]\ndirectory = {:?}\n",
                storage.display().to_string(),
                storage.join("accountsdb").display().to_string(),
            ),
        )?;
        args.push(config.display().to_string());
    } else {
        args.extend(
            [
                "--no-tui",
                "--reset",
                "--lifecycle",
                "ephemeral",
                "--storage",
                storage.to_str().unwrap(),
            ]
            .map(String::from),
        );
    }
    args.extend([
        "--remotes".into(),
        format!("http://127.0.0.1:{BASE_RPC_PORT}"),
        "--remotes".into(),
        format!("ws://127.0.0.1:{BASE_WS_PORT}"),
        "--listen".into(),
        format!("127.0.0.1:{ER_RPC_PORT}"),
    ]);
    eprintln!("[stack] ephemeral-validator major version {major}");
    Ok(args)
}

/// Major version of the `ephemeral-validator` on `PATH`, from its
/// `--version` line (`magicblock-config X.Y.Z`).
fn ephemeral_validator_major_version() -> Result<u64> {
    let out = Command::new("ephemeral-validator")
        .arg("--version")
        .output()
        .context("run `ephemeral-validator --version`")?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .find_map(|w| {
            w.split('.')
                .next()?
                .parse()
                .ok()
                .filter(|_| w.contains('.'))
        })
        .ok_or_else(|| anyhow!("unrecognised `ephemeral-validator --version` output: {text:?}"))
}

/// Block until `account` is no longer delegated on the base layer.
fn wait_until_undelegated(base: &RpcClient, account: &Pubkey, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        // Only a *missing* account proves undelegation; any other RPC error is
        // transient and must not let the assertion pass vacuously.
        let delegated = match base.get_account(account) {
            Ok(a) => a.owner == delegation_program_id(),
            Err(e) if e.to_string().contains("AccountNotFound") => false,
            Err(e) if Instant::now() >= deadline => {
                return Err(anyhow::Error::new(e).context("read cranker account on base"))
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        if !delegated {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("cranker {account} was still delegated {timeout:?} after shutdown");
        }
        thread::sleep(Duration::from_millis(500));
    }
}

// --- Scenario helpers -------------------------------------------------------

/// Fail fast when fixed local ports are still held by a prior run's validators.
fn assert_ports_free() -> Result<()> {
    use std::net::TcpListener;
    for (port, label) in [
        (BASE_RPC_PORT, "mb-test-validator"),
        (BASE_WS_PORT, "mb-test-validator pubsub"),
        (BASE_FAUCET_PORT, "mb-test-validator faucet"),
        (ER_RPC_PORT, "ephemeral-validator"),
        // A stale process on the WS port alone leaves the new rollup's RPC
        // looking healthy while the cranker and watcher attach to the old one.
        (ER_WS_PORT, "ephemeral-validator pubsub"),
    ] {
        if TcpListener::bind(("127.0.0.1", port)).is_err() {
            bail!(
                "127.0.0.1:{port} is already in use ({label}). \
                 A prior e2e run may have left validators running after Ctrl+C. \
                 Stop them with: pkill -INT -f 'mb-test-validator|ephemeral-validator|hydra-cranker'"
            );
        }
    }
    Ok(())
}

fn wait_for_ports_free(timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match assert_ports_free() {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn cleanup_leftover_stack_processes() {
    if std::env::var_os("CI").is_none() {
        return;
    }

    signal_stack_processes("-INT");
    thread::sleep(Duration::from_millis(500));
    signal_stack_processes("-KILL");
}

fn signal_stack_processes(signal: &str) {
    let _ = Command::new("pkill")
        .args([signal, "-f", STACK_PROCESS_PATTERN])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Create `NUM_CRANKS` cranks on the rollup in parallel.
/// Returns their PDAs in index order. Callers that start the cranker first must
/// not assert account existence here: finite cranks can execute and close before
/// the confirmed create transaction returns.
fn create_cranks(sponsor: &Keypair, fee_payer: &Keypair, noop_id: Pubkey) -> Result<Vec<Pubkey>> {
    let rpc_url = format!("http://127.0.0.1:{ER_RPC_PORT}");
    let commitment = CommitmentConfig::confirmed();
    let mut cranks = vec![Pubkey::default(); NUM_CRANKS];

    std::thread::scope(|scope| {
        let mut handles: Vec<
            std::thread::ScopedJoinHandle<'_, Result<(usize, Pubkey), anyhow::Error>>,
        > = Vec::with_capacity(NUM_CRANKS);
        for i in 0..NUM_CRANKS {
            let rpc_url = rpc_url.clone();
            handles.push(scope.spawn(move || {
                let rpc = RpcClient::new_with_commitment(rpc_url, commitment);
                let crank = create_crank(&rpc, sponsor, fee_payer, crank_seed(i), noop_id, i)?;
                Ok((i, crank))
            }));
        }
        for handle in handles {
            let (i, crank) = handle
                .join()
                .map_err(|_| anyhow!("create crank thread panicked"))??;
            cranks[i] = crank;
        }
        Ok::<(), anyhow::Error>(())
    })?;

    eprintln!("[stack] created {NUM_CRANKS} crank(s)");
    Ok(cranks)
}

/// A distinct 32-byte crank seed for index `i` (LE-encoded, so it stays unique
/// well past 255 cranks).
fn crank_seed(i: usize) -> [u8; 32] {
    let mut seed = [0u8; 32];
    seed[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
    seed
}

/// Spawn the cranker against the rollup and register it for teardown.
fn spawn_cranker(
    stack: &mut Stack,
    cranker_bin: &Path,
    cranker_kp_path: &Path,
    tmp: &Path,
) -> Result<()> {
    let cranker = spawn_cranker_process(cranker_bin, cranker_kp_path, tmp, &[])?;
    stack.push("hydra-cranker", cranker);
    Ok(())
}

/// Start the cranker process against the rollup, with `extra_args` appended.
/// Returns the child so a caller can wait on it instead of tearing it down.
fn spawn_cranker_process(
    cranker_bin: &Path,
    cranker_kp_path: &Path,
    tmp: &Path,
    extra_args: &[&str],
) -> Result<Child> {
    eprintln!("[stack] starting hydra-cranker → rollup");
    let rpc_url = format!("http://127.0.0.1:{ER_RPC_PORT}");
    let ws_url = format!("ws://127.0.0.1:{ER_WS_PORT}");
    let base_rpc_url = format!("http://127.0.0.1:{BASE_RPC_PORT}");
    let mut args: Vec<&str> = vec![
        "--rpc-url",
        &rpc_url,
        "--ws-url",
        &ws_url,
        "--keypair",
        cranker_kp_path.to_str().unwrap(),
        // The cranker delegates itself at startup and undelegates on shutdown,
        // both of which need the base layer.
        "--base-rpc-url",
        &base_rpc_url,
        // Target the ephemeral-rollup program (runtime selection, not a build
        // feature).
        "--ephemeral",
        // Triggers must skip preflight: the rollup only clones referenced
        // accounts on the real send path, not during preflight simulation.
        "--trigger-skip-preflight",
    ];
    args.extend_from_slice(extra_args);
    spawn(
        cranker_bin.to_str().unwrap(),
        &args,
        fs::File::create(tmp.join("cranker.log"))?,
        &[("RUST_LOG", "info")],
    )
}

/// Start the cranker with a keypair it cannot get delegated and assert it exits
/// non-zero rather than running. A short `--delegation-timeout-secs` keeps the
/// test quick while still exercising the retry loop.
fn assert_cranker_exits_undelegated(
    cranker_bin: &Path,
    cranker_kp_path: &Path,
    tmp: &Path,
) -> Result<()> {
    let mut child = spawn_cranker_process(
        cranker_bin,
        cranker_kp_path,
        tmp,
        &["--delegation-timeout-secs", "5"],
    )?;

    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("cranker kept running with an undelegated keypair; it must refuse to start");
            }
        }
    };

    if status.success() {
        bail!("cranker exited 0 with an undelegated keypair; it must fail");
    }

    // The message is the whole point — an operator has to be able to tell this
    // apart from an ordinary RPC problem. Match the two ways the startup
    // delegation actually fails, not the bare word "delegat": the happy-path
    // "delegating cranker … to validator …" line is logged before the send, so
    // it is present in every run and would match anything.
    let log = fs::read_to_string(tmp.join("cranker.log")).unwrap_or_default();
    if !log.contains("delegate cranker") && !log.contains("is not delegated to this rollup") {
        bail!("cranker exited {status:?} but not with a delegation failure:\n{log}");
    }
    eprintln!("[stack] cranker refused to start while undelegated ({status})");
    Ok(())
}

/// Assert the cranker cached zero cranks at startup *and* that its
/// `programSubscribe` watcher is connected. Both matter: the empty cache proves
/// a later fire came from a live notification rather than a bootstrap scan, and
/// waiting for the subscription closes the window in which a crank created
/// between the watcher's own `getProgramAccounts` scan (`watch.rs`) and its
/// subscribe would never be discovered at all.
fn assert_cranker_watching_empty(tmp: &Path) -> Result<()> {
    let log = tmp.join("cranker.log");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let contents = fs::read_to_string(&log).unwrap_or_default();
        if let Some(line) = contents
            .lines()
            .find(|l| l.contains("crank(s) cached") && !l.contains("bootstrap: 0 crank(s) cached"))
        {
            bail!("cranker bootstrap was not empty: {line:?}");
        }
        if contents.contains("bootstrap: 0 crank(s) cached")
            && contents.contains("programSubscribe connected")
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("cranker did not bootstrap and connect programSubscribe within 10s");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

// --- Sponsor delegation -----------------------------------------------------

/// Make `account` an **on-curve delegated** account so the rollup will let its
/// own lamports change during a transaction. On the rollup, an account whose
/// lamports change must be `delegated()` — for the fee payer specifically, a
/// non-delegated write is rejected with `InvalidAccountForFee`
/// (`magicblock-svm/.../access_permissions.rs`); an undelegated escrow does
/// *not* set that flag on the wallet. The supported path is the on-curve
/// delegation flow (see MagicBlock's `oncurve-delegation` example): the wallet
/// `assign`s itself to the delegation program, then is delegated to the
/// validator, in one base-layer transaction. The rollup restores the original
/// (system) owner when it clones the account, so a delegated on-curve wallet is
/// still a valid fee payer there.
///
/// A separate, system-owned `fee_payer` covers this base-layer transaction fee —
/// on the base, `account` is owned by the delegation program after `assign`, so
/// it can't be the fee payer nor `system_program::transfer`.
fn delegate(base: &RpcClient, account: &Keypair, fee_payer: &Keypair) -> Result<()> {
    let dlp = delegation_program_id();
    let system = system_program_id();
    let acct = account.pubkey();

    // The wallet reassigns its own owner to the delegation program (it signs).
    let assign_ix = system_instruction::assign(&acct, &dlp);

    // delegation program `Delegate` (disc 0). PDAs: delegate buffer under the
    // *owner* (system) program, record + metadata under the delegation program.
    let (buffer, _) = Pubkey::find_program_address(&[b"buffer", acct.as_ref()], &system);
    let (record, _) = Pubkey::find_program_address(&[b"delegation", acct.as_ref()], &dlp);
    let (metadata, _) =
        Pubkey::find_program_address(&[b"delegation-metadata", acct.as_ref()], &dlp);
    // Data: disc u64 LE, borsh `{ commit_frequency_ms: u32, seeds: Vec<Vec<u8>>,
    // validator: Option<Pubkey> }`. Empty seeds → on-curve account (no PDA
    // seed check); validator pinned to the rollup so it adopts the delegation.
    let mut data = Vec::new();
    data.extend_from_slice(&0u64.to_le_bytes());
    data.extend_from_slice(&u32::MAX.to_le_bytes()); // commit_frequency_ms
    data.extend_from_slice(&0u32.to_le_bytes()); // seeds: empty
    data.push(1u8); // validator: Some(..)
    data.extend_from_slice(er_validator_identity().as_ref());
    let delegate_ix = Instruction {
        program_id: dlp,
        accounts: vec![
            AccountMeta::new(fee_payer.pubkey(), true), // payer
            AccountMeta::new(acct, true),               // delegated account, signs
            AccountMeta::new_readonly(system, false),   // owner program
            AccountMeta::new(buffer, false),            // delegate buffer PDA
            AccountMeta::new(record, false),            // delegation record PDA
            AccountMeta::new(metadata, false),          // delegation metadata PDA
            AccountMeta::new_readonly(system, false),
        ],
        data,
    };
    send(
        base,
        &[assign_ix, delegate_ix],
        &fee_payer.pubkey(),
        &[fee_payer, account],
    )
    .with_context(|| format!("delegate {acct} (on-curve)"))
}

// --- Crank helpers ----------------------------------------------------------

/// Build + send one `CreateEphemeral` for the crank derived from `seed`,
/// scheduling a single noop. `sponsor` (delegated) signs and pays the rent;
/// `fee_payer` (system-owned) covers the transaction fee. Returns the crank PDA.
fn create_crank(
    rpc: &RpcClient,
    sponsor: &Keypair,
    fee_payer: &Keypair,
    seed: [u8; 32],
    noop: Pubkey,
    crank_index: usize,
) -> Result<Pubkey> {
    let (crank, _bump) = eph::find_crank_pda(&seed);
    let fire_id = crank_fire_id(crank_index);
    let sched = ScheduledIx {
        program_id: noop.to_bytes(),
        metas: &[],
        data: &fire_id.to_le_bytes(),
    };
    let create = eph::create(
        sponsor.pubkey(),
        crank,
        &CreateArgs {
            seed,
            authority: [0u8; 32], // no cancel authority → permissionless, runs forever
            start_slot: 0,
            interval_slots: INTERVAL_SLOTS,
            remaining: TARGET_EXECUTIONS,
            priority_tip: 0,
            cu_limit: 0,
            scheduled: std::slice::from_ref(&sched),
        },
    );
    let fund_ix = system_instruction::transfer(
        &sponsor.pubkey(),
        &crank,
        CRANKER_REWARD * TARGET_EXECUTIONS,
    );
    send(
        rpc,
        &[create, fund_ix],
        &fee_payer.pubkey(),
        &[fee_payer, sponsor],
    )
    .context("create crank on rollup")?;
    Ok(crank)
}

// --- Magic program compatibility --------------------------------------------

/// The legacy Magic program. Older `hydra-api` builders put it in the
/// `magic_program` slot; the ephemeral program must keep accepting it.
const LEGACY_MAGIC_PROGRAM_ID: &str = "Magic11111111111111111111111111111111111111";

/// Which MagicBlock program a `Create`/`Cancel` names in its `magic_program` slot.
#[derive(Clone, Copy, Debug)]
enum MagicProgram {
    /// The Magic Account program (`EphSystem…`), the builders' default.
    MagicAccount,
    /// The legacy Magic program (`Magic111…`).
    Legacy,
}

impl MagicProgram {
    fn id(self) -> Pubkey {
        match self {
            MagicProgram::MagicAccount => eph::MAGIC_ACCOUNT_PROGRAM_ID,
            MagicProgram::Legacy => Pubkey::from_str(LEGACY_MAGIC_PROGRAM_ID).unwrap(),
        }
    }
}

/// Seeds for the compatibility cranks, clear of `crank_seed(0..NUM_CRANKS)`.
fn compat_seed(i: usize) -> [u8; 32] {
    crank_seed(1_000 + i)
}

/// An ephemeral `Create` with `magic` in the `magic_program` slot (slot 3).
#[allow(clippy::too_many_arguments)]
fn create_ix_via(
    sponsor: &Pubkey,
    seed: [u8; 32],
    noop: Pubkey,
    authority: [u8; 32],
    remaining: u64,
    interval_slots: u64,
    magic: Pubkey,
) -> (Pubkey, Instruction) {
    let (crank, _bump) = eph::find_crank_pda(&seed);
    let sched = ScheduledIx {
        program_id: noop.to_bytes(),
        metas: &[],
        data: &[],
    };
    let mut create = eph::create(
        *sponsor,
        crank,
        &CreateArgs {
            seed,
            authority,
            start_slot: 0,
            interval_slots,
            remaining,
            priority_tip: 0,
            cu_limit: 0,
            scheduled: std::slice::from_ref(&sched),
        },
    );
    assert_eq!(create.accounts[3].pubkey, eph::MAGIC_ACCOUNT_PROGRAM_ID);
    create.accounts[3].pubkey = magic;
    (crank, create)
}

/// `true` once `crank` is deallocated (missing, or an empty zero-lamport husk).
fn crank_gone(rpc: &RpcClient, crank: &Pubkey) -> Result<bool> {
    let acct = rpc
        .get_account_with_commitment(crank, CommitmentConfig::confirmed())
        .with_context(|| format!("read crank {crank}"))?
        .value;
    Ok(match acct {
        None => true,
        Some(a) => a.lamports == 0 && a.data.is_empty(),
    })
}

/// Owned cranks, every create × cancel pairing of the two MagicBlock programs.
/// Each round trip must leave the sponsor (authority + recipient) exactly where
/// it started: the vault rent comes back through whichever program closed the
/// account, and the crank's balance is drained back too. Then an impostor
/// program in the slot must be rejected.
fn magic_program_compat(
    er: &RpcClient,
    sponsor: &Keypair,
    fee_payer: &Keypair,
    noop: Pubkey,
) -> Result<()> {
    use MagicProgram::*;
    const FUND: u64 = 1_000_000;
    let pairs = [
        (MagicAccount, MagicAccount),
        (Legacy, Legacy),
        (Legacy, MagicAccount),
        (MagicAccount, Legacy),
    ];
    for (i, (create_via, cancel_via)) in pairs.into_iter().enumerate() {
        let before = er.get_balance(&sponsor.pubkey())?;
        // Far-future interval and no cranker running: nothing fires meanwhile.
        let (crank, create) = create_ix_via(
            &sponsor.pubkey(),
            compat_seed(i),
            noop,
            sponsor.pubkey().to_bytes(),
            1,
            1_000_000,
            create_via.id(),
        );
        let fund = system_instruction::transfer(&sponsor.pubkey(), &crank, FUND);
        send(
            er,
            &[create, fund],
            &fee_payer.pubkey(),
            &[fee_payer, sponsor],
        )
        .with_context(|| format!("create via {create_via:?}"))?;

        let acct = er
            .get_account(&crank)
            .with_context(|| format!("crank created via {create_via:?}"))?;
        if acct.owner != ix::EPHEMERAL_PROGRAM_ID || acct.data.is_empty() || acct.lamports != FUND {
            bail!(
                "crank created via {create_via:?} looks wrong: owner {}, {} bytes, {} lamports",
                acct.owner,
                acct.data.len(),
                acct.lamports
            );
        }

        let mut cancel = eph::cancel(sponsor.pubkey(), crank, sponsor.pubkey());
        assert_eq!(cancel.accounts[4].pubkey, eph::MAGIC_ACCOUNT_PROGRAM_ID);
        cancel.accounts[4].pubkey = cancel_via.id();
        send(er, &[cancel], &fee_payer.pubkey(), &[fee_payer, sponsor])
            .with_context(|| format!("cancel via {cancel_via:?} (created via {create_via:?})"))?;

        if !crank_gone(er, &crank)? {
            bail!("crank created via {create_via:?} still exists after cancel via {cancel_via:?}");
        }
        let after = er.get_balance(&sponsor.pubkey())?;
        if after != before {
            bail!(
                "create via {create_via:?} + cancel via {cancel_via:?}: sponsor went \
                 {before} -> {after} lamports, expected a full refund"
            );
        }
        eprintln!(
            "[compat] create via {create_via:?} + cancel via {cancel_via:?}: ok, sponsor refunded in full"
        );
    }

    // A real, executable program that is not a MagicBlock one: rejected before
    // any CPI, and no account is created.
    let (crank, create) = create_ix_via(
        &sponsor.pubkey(),
        compat_seed(99),
        noop,
        [0u8; 32],
        1,
        1_000_000,
        noop,
    );
    match send(er, &[create], &fee_payer.pubkey(), &[fee_payer, sponsor]) {
        Ok(_) => bail!("create with an impostor magic program succeeded"),
        Err(e) => {
            let msg = format!("{e:#}");
            if !msg.contains("invalid account data") && !msg.contains("InvalidAccountData") {
                bail!("impostor create failed for the wrong reason: {msg}");
            }
        }
    }
    if !crank_gone(er, &crank)? {
        bail!("impostor create left a crank behind");
    }
    eprintln!("[compat] impostor magic program rejected");
    Ok(())
}

/// Unowned single-shot cranks created through each MagicBlock program; the
/// cranker must close both once they are closable (exhausted, or stale). Its
/// `Close` goes through the Magic Account program, so the legacy-created one is
/// closed cross-program.
#[allow(clippy::too_many_arguments)]
fn cranker_closes_cranks_from_both_magic_programs(
    stack: &mut Stack,
    er: &RpcClient,
    base: &RpcClient,
    sponsor: &Keypair,
    fee_payer: &Keypair,
    cranker: &Keypair,
    noop: Pubkey,
    cranker_bin: &Path,
    cranker_kp_path: &Path,
    tmp: &Path,
) -> Result<()> {
    let mut cranks = Vec::new();
    for (i, via) in [MagicProgram::Legacy, MagicProgram::MagicAccount]
        .into_iter()
        .enumerate()
    {
        let (crank, create) = create_ix_via(
            &sponsor.pubkey(),
            compat_seed(10 + i),
            noop,
            [0u8; 32],
            1,
            INTERVAL_SLOTS,
            via.id(),
        );
        let fund = system_instruction::transfer(&sponsor.pubkey(), &crank, CRANKER_REWARD);
        send(
            er,
            &[create, fund],
            &fee_payer.pubkey(),
            &[fee_payer, sponsor],
        )
        .with_context(|| format!("create single-shot crank via {via:?}"))?;
        assert_crank_exists(er, &crank)?;
        cranks.push((via, crank));
    }

    spawn_cranker(stack, cranker_bin, cranker_kp_path, tmp)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    for (via, crank) in &cranks {
        while !crank_gone(er, crank)? {
            if Instant::now() >= deadline {
                bail!("cranker did not close the crank created via {via:?} within 60s");
            }
            thread::sleep(Duration::from_millis(250));
        }
        eprintln!("[compat] cranker closed the crank created via {via:?}");
    }

    stack.stop("hydra-cranker");
    wait_until_undelegated(base, &cranker.pubkey(), Duration::from_secs(30))?;
    Ok(())
}

/// Distinct id encoded in each crank's scheduled noop ix data and echoed in
/// `noop-fired:<id>` logs.
fn crank_fire_id(index: usize) -> u64 {
    (index as u64) + 1
}

fn crank_index_from_fire_id(id: u64) -> Result<usize> {
    if id == 0 || id > NUM_CRANKS as u64 {
        bail!("unexpected noop fire id {id}");
    }
    Ok((id - 1) as usize)
}

fn assert_crank_exists(rpc: &RpcClient, crank: &Pubkey) -> Result<()> {
    rpc.get_account(crank)
        .with_context(|| format!("get crank account {crank}"))?;
    Ok(())
}

#[derive(Clone)]
struct FireWatch {
    fires: Vec<Vec<Option<Duration>>>,
}

/// Background `logsSubscribe` on the noop program. Accumulates `noop-fired:<id>`
/// notifications until [`LogFireWatcher::wait_until`] returns.
struct LogFireWatcher {
    state: Arc<Mutex<FireWatch>>,
    shutdown: Arc<AtomicBool>,
    // The synchronous client's Drop is documented as unbounded, so it is never
    // run inline — [`close_subscription`] releases it off-thread instead.
    sub: ManuallyDrop<solana_pubsub_client::pubsub_client::PubsubLogsClientSubscription>,
    thread: Option<JoinHandle<()>>,
}

impl LogFireWatcher {
    fn spawn(noop_id: Pubkey) -> Result<Self> {
        let ws_url = format!("ws://127.0.0.1:{ER_WS_PORT}");
        let (sub, rx) = PubsubClient::logs_subscribe(
            &ws_url,
            RpcTransactionLogsFilter::Mentions(vec![noop_id.to_string()]),
            RpcTransactionLogsConfig {
                commitment: Some(CommitmentConfig::confirmed()),
            },
        )
        .context("logsSubscribe connect")?;
        eprintln!("[watch] logsSubscribe connected (noop {noop_id})");

        let started = Instant::now();
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(FireWatch {
            fires: vec![vec![None; TARGET_EXECUTIONS as usize]; NUM_CRANKS],
        }));
        let state_bg = state.clone();
        let shutdown_bg = shutdown.clone();
        let thread = thread::spawn(move || loop {
            if shutdown_bg.load(Ordering::Relaxed) {
                break;
            }
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(resp) => {
                    if resp.value.err.is_some() {
                        continue;
                    }
                    let mut guard = match state_bg.lock() {
                        Ok(g) => g,
                        Err(_) => break,
                    };
                    for line in &resp.value.logs {
                        let Some(id) = parse_noop_fired_log(line) else {
                            continue;
                        };
                        let Ok(idx) = crank_index_from_fire_id(id) else {
                            continue;
                        };

                        for fire in guard.fires[idx].iter_mut() {
                            if fire.is_none() {
                                eprintln!("[watch] crank {idx} fired at {:?}", started.elapsed());
                                *fire = Some(started.elapsed());
                                break;
                            }
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        });

        Ok(Self {
            state,
            shutdown,
            sub: ManuallyDrop::new(sub),
            thread: Some(thread),
        })
    }

    /// Wait up to `deadline` for every crank to reach `TARGET_EXECUTIONS`. The
    /// clock starts *here*, not at [`Self::spawn`]: the watcher is created
    /// before the cranks and the cranker exist, and their setup (confirmed
    /// transactions, the cranker's self-delegation) can easily outlast the
    /// budget on its own.
    fn wait_until(&self, deadline: Duration) -> Result<FireWatch> {
        let started = Instant::now();
        while started.elapsed() < deadline {
            let done = {
                let guard = self.state.lock().expect("fire watch poisoned");
                guard.fires.iter().flatten().all(|fire| fire.is_some())
            };
            if done {
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        Ok(self.state.lock().expect("fire watch poisoned").clone())
    }
}

/// Tear the subscription down on *any* exit path, so an error between
/// [`LogFireWatcher::spawn`] and the wait never leaks a live socket and a
/// spinning thread into the rest of the test binary.
impl Drop for LogFireWatcher {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // SAFETY: `sub` is taken exactly once, here, and never touched again.
        close_subscription(unsafe { ManuallyDrop::take(&mut self.sub) });
    }
}

fn close_subscription(sub: PubsubLogsClientSubscription) {
    let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
    thread::spawn(move || {
        drop(sub);
        let _ = done_tx.send(());
    });
    match done_rx.recv_timeout(Duration::from_millis(500)) {
        Ok(()) => eprintln!("[watch] logsSubscribe closed"),
        Err(_) => eprintln!("[watch] logsSubscribe close still pending; finishing at teardown"),
    }
}

fn parse_noop_fired_log(line: &str) -> Option<u64> {
    let rest = line.split_once(NOOP_FIRED_PREFIX)?.1;
    rest.trim().parse().ok()
}

// --- RPC helpers ------------------------------------------------------------

/// Send + confirm a transaction with an explicit `fee_payer` and signer set.
///
/// Always `skip_preflight`: on the rollup, account cloning / delegation
/// adoption happens in the real send path (`chainlink::ensure_transaction_accounts`),
/// not in preflight simulation, so a simulation would wrongly reject the fee
/// payer. We poll the signature for the real outcome instead.
fn send(
    rpc: &RpcClient,
    ixs: &[Instruction],
    fee_payer: &Pubkey,
    signers: &[&Keypair],
) -> Result<()> {
    // The rollup clones referenced accounts from the base on first use; right
    // after startup that can transiently fail (`No clients provided for
    // Subscribe`) before its WS client pool is warm. These failures happen at
    // submission, before execution, so retrying is safe and idempotent.
    let mut last_err = None;
    for attempt in 0..8 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(1500));
        }
        match try_send(rpc, ixs, fee_payer, signers) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let msg = format!("{e:#}");
                // A genuine on-chain revert won't get better with retries.
                if msg.contains("reverted") {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("send failed")))
}

fn try_send(
    rpc: &RpcClient,
    ixs: &[Instruction],
    fee_payer: &Pubkey,
    signers: &[&Keypair],
) -> Result<()> {
    use solana_rpc_client_api::config::RpcSendTransactionConfig;
    let bh = rpc.get_latest_blockhash().context("latest_blockhash")?;
    let msg = Message::new(ixs, Some(fee_payer));
    let tx = Transaction::new(signers, msg, bh);
    let sig = rpc
        .send_transaction_with_config(
            &tx,
            RpcSendTransactionConfig {
                skip_preflight: true,
                ..Default::default()
            },
        )
        .context("send_transaction")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match rpc.get_signature_status(&sig)? {
            Some(Ok(())) => return Ok(()),
            Some(Err(e)) => bail!("tx {sig} reverted: {e:?}"),
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(250)),
            None => bail!("tx {sig} not confirmed within 30s"),
        }
    }
}

/// Block until `rpc` reports a slot, or `timeout` elapses.
fn wait_for_rpc(rpc: &RpcClient, label: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match rpc.get_slot() {
            Ok(slot) if slot > 0 => {
                eprintln!("[stack] {label} healthy at slot {slot}");
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => last_err = e.to_string(),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    bail!("{label} did not become healthy within {timeout:?}: {last_err}");
}

fn airdrop(rpc: &RpcClient, who: &Pubkey, lamports: u64) -> Result<()> {
    let sig = rpc
        .request_airdrop(who, lamports)
        .with_context(|| format!("airdrop to {who}"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if rpc.confirm_transaction(&sig).unwrap_or(false) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    bail!("airdrop to {who} not confirmed in time");
}

/// MagicBlock delegation program (preloaded on the base by mb-test-validator).
fn delegation_program_id() -> Pubkey {
    Pubkey::from_str("DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh").unwrap()
}
fn system_program_id() -> Pubkey {
    Pubkey::from_str("11111111111111111111111111111111").unwrap()
}
/// The ephemeral-validator's default identity (from its bundled keypair). The
/// fee-payer escrow must be delegated to this validator for the rollup to adopt
/// it. Logged at rollup startup as "Validator identity".
fn er_validator_identity() -> Pubkey {
    Pubkey::from_str("mAGicPQYBMvcYveUZA5F5UNNwyHvfYh5xkLS2Fr1mev").unwrap()
}

// --- Process orchestration --------------------------------------------------

/// Owns the spawned child processes and tears them down (SIGTERM, then SIGKILL)
/// on drop — including on panic, so a failing assertion never leaks validators.
struct Stack {
    children: Vec<(String, Child)>,
    tmp: TempDir,
}

impl Stack {
    fn push(&mut self, name: &str, child: Child) {
        self.children.push((name.to_string(), child));
    }

    /// Stop one named child now, leaving the rest of the stack running, so a
    /// scenario can observe what that process does on shutdown — the cranker's
    /// undelegate needs the rollup and base still up.
    fn stop(&mut self, name: &str) {
        if let Some(idx) = self.children.iter().position(|(n, _)| n == name) {
            let (n, mut child) = self.children.remove(idx);
            terminate(&n, &mut child);
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        // Reverse order: cranker, then rollup, then base.
        for (name, child) in self.children.iter_mut().rev() {
            terminate(name, child);
        }
    }
}

/// Terminate the child's whole process group. The validators are launched via
/// npm wrappers that re-spawn the real binary as a grandchild and forward only
/// SIGINT — so a plain `kill <wrapper>` orphans the validator. Each child is
/// spawned as its own process-group leader (`process_group(0)`), so a negative
/// PID signals the wrapper *and* the grandchild. SIGINT first (graceful), then
/// SIGKILL.
fn terminate(name: &str, child: &mut Child) {
    let pid = child.id();
    let group = format!("-{pid}"); // negative PID = the process group
                                   // `2>/dev/null` equivalent: a group whose members already exited makes
                                   // `kill` print "No such process" — harmless noise we suppress.
                                   //
                                   // `-s SIG --` is the portable spelling, and the `--` is load-bearing:
                                   // procps-ng `kill` (Linux/CI) parses a bare `-<pgid>` as another option
                                   // rather than a negative PID and **exits 0 without signalling anything**,
                                   // while BSD `kill` (macOS) accepts it. Ending option parsing makes both
                                   // read it as a process group. Without this the cranker never saw SIGINT
                                   // on CI, so it skipped its graceful shutdown (and its undelegate).
    let signal = |sig: &str| {
        let _ = Command::new("kill")
            .args(["-s", sig, "--"])
            .arg(&group)
            .stderr(Stdio::null())
            .status();
    };
    signal("INT");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => break,
        }
    }
    // Force-kill the whole group regardless, to be sure no grandchild lingers.
    signal("KILL");
    let _ = child.kill();
    let _ = child.wait();
    let _ = name;
}

/// Spawn a child process, sending stdout/stderr to `log`, with `envs` set. The
/// child leads its own process group so [`terminate`] can signal the whole tree
/// (npm wrapper + the real validator binary it re-spawns).
fn spawn(program: &str, args: &[&str], log: fs::File, envs: &[(&str, &str)]) -> Result<Child> {
    use std::os::unix::process::CommandExt;
    let err_log = log.try_clone().context("clone log handle")?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err_log))
        .process_group(0);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.spawn().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            anyhow!("`{program}` not found on PATH — see this test's prerequisites")
        } else {
            anyhow!("failed to spawn `{program}`: {e}")
        }
    })
}

/// Print fee/escrow-relevant lines plus the tail of a log file (best effort).
fn dump_log(dir: &Path, name: &str) {
    const KEYWORDS: &[&str] = &[
        "fee", "escrow", "balance", "payer", "invalid", "delegat", "error", "warn", "clon",
    ];
    match fs::read_to_string(dir.join(name)) {
        Ok(s) => {
            let lines: Vec<&str> = s.lines().collect();
            let all_matched: Vec<&str> = lines
                .iter()
                .filter(|l| {
                    let low = l.to_lowercase();
                    KEYWORDS.iter().any(|k| low.contains(k))
                })
                .copied()
                .collect();
            let matched = &all_matched[all_matched.len().saturating_sub(40)..];
            let tail = &lines[lines.len().saturating_sub(15)..];
            eprintln!(
                "----- {name} (relevant) -----\n{}\n----- {name} (tail) -----\n{}\n-------------------------",
                matched.join("\n"),
                tail.join("\n")
            );
        }
        Err(e) => eprintln!("----- {name}: <unreadable: {e}> -----"),
    }
}

// --- Paths ------------------------------------------------------------------

/// Hydra workspace root (`tests/e2e` → `../..`).
fn workspace_root() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.pop();
    p
}

fn artifact(rel: &str) -> Result<PathBuf> {
    let p = workspace_root().join(rel);
    if !p.exists() {
        bail!(
            "missing build artifact {} — see the prerequisites in this file's doc comment",
            p.display()
        );
    }
    Ok(p)
}

/// Build the `hydra-cranker` binary and return its path. The cranker is a
/// single binary that selects the ephemeral program at runtime (`--ephemeral`),
/// so no special feature is needed — we just ensure it's freshly built.
fn build_cranker() -> Result<PathBuf> {
    let root = workspace_root();
    eprintln!("[stack] building hydra-cranker");
    let status = Command::new(env!("CARGO"))
        .current_dir(&root)
        .args(["build", "-p", "hydra-cranker"])
        .status()
        .context("spawn cargo build for hydra-cranker")?;
    if !status.success() {
        bail!("cargo build -p hydra-cranker failed");
    }
    artifact("target/debug/hydra-cranker")
}

/// Write a keypair to a JSON byte-array file (the `--keypair` flag format).
fn write_keypair(dir: &Path, name: &str, kp: &Keypair) -> Result<PathBuf> {
    let path = dir.join(name);
    let bytes = kp.to_bytes();
    let json: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
    fs::write(&path, format!("[{}]", json.join(","))).context("write keypair file")?;
    Ok(path)
}

/// A self-deleting temp directory for validator ledgers/storage and keypairs.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let mut p = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        p.push(format!("hydra-e2e-{nanos}"));
        fs::create_dir_all(&p).with_context(|| format!("create temp dir {}", p.display()))?;
        Ok(TempDir(p))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Keep the dir (logs, ledgers) for post-mortem when debugging.
        if std::env::var_os("KEEP_E2E_LOGS").is_some() {
            eprintln!("[stack] KEEP_E2E_LOGS set — leaving {}", self.0.display());
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}
