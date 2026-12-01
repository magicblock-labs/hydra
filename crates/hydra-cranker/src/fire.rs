//! Build + submit crank transactions.

use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use hydra_api::instruction as ix;
use solana_client::rpc_client::RpcClient;
use solana_commitment_config::CommitmentLevel;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_message::Message;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::RpcSendTransactionConfig;
use solana_sdk_ids::compute_budget;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::Transaction;

use crate::cache::CrankEntry;
use crate::metrics;

/// How long `fire_trigger` waits to observe a `skip_preflight` tx land before
/// returning an error, in slots. Gives the leader and a couple of forks room
/// to commit; longer than this and the tx is almost certainly dropped, which
/// we want to surface as a failure so backoff kicks in. Scaled by the
/// measured slot duration (see [`crate::mode::slot_duration`]).
const SKIP_PREFLIGHT_CONFIRM_SLOTS: u32 = 30;

fn skip_preflight_poll_interval() -> Duration {
    crate::mode::slot_duration()
}

fn skip_preflight_confirm_timeout() -> Duration {
    crate::mode::slot_duration().saturating_mul(SKIP_PREFLIGHT_CONFIRM_SLOTS)
}

/// `SetComputeUnitPrice(u64)` — discriminator 3, then price LE.
fn set_compute_unit_price(micro_lamports_per_cu: u64) -> Instruction {
    let mut data = Vec::with_capacity(9);
    data.push(3);
    data.extend_from_slice(&micro_lamports_per_cu.to_le_bytes());
    Instruction {
        program_id: compute_budget::ID,
        accounts: Vec::new(),
        data,
    }
}

/// `SetComputeUnitLimit(u32)` — discriminator 2, then limit LE.
fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = Vec::with_capacity(5);
    data.push(2);
    data.extend_from_slice(&units.to_le_bytes());
    Instruction {
        program_id: compute_budget::ID,
        accounts: Vec::new(),
        data,
    }
}

fn trigger_instructions(
    trigger: Instruction,
    scheduled: Vec<Instruction>,
    cu_limit: u32,
    priority_fee_micro_lamports: u64,
) -> Vec<Instruction> {
    let mut ixs: Vec<Instruction> = Vec::with_capacity(3 + scheduled.len());
    if cu_limit > 0 {
        ixs.push(set_compute_unit_limit(cu_limit));
    }
    if priority_fee_micro_lamports > 0 {
        ixs.push(set_compute_unit_price(priority_fee_micro_lamports));
    }
    ixs.push(trigger);
    ixs.extend(scheduled);
    ixs
}

pub fn fire_trigger(
    rpc: &RpcClient,
    cranker: &Keypair,
    entry: &CrankEntry,
    priority_fee_micro_lamports: u64,
    skip_preflight: bool,
) -> Result<Signature> {
    let scheduled = ix::scheduled_ixs_from_crank(&entry.data)
        .ok_or_else(|| anyhow!("malformed crank tail for {}", entry.pubkey))?;
    // Same accounts in both programs; only the program ID differs.
    let trigger = if crate::mode::is_ephemeral() {
        ix::ephemeral::trigger(entry.pubkey, cranker.pubkey())
    } else {
        ix::base::trigger(entry.pubkey, cranker.pubkey())
    };
    let blockhash = rpc.get_latest_blockhash().map_err(|e| {
        metrics::metrics()
            .rpc_errors_total
            .with_label_values(&["get_latest_blockhash"])
            .inc();
        anyhow::Error::new(e).context("latest_blockhash")
    })?;
    let ixs = trigger_instructions(
        trigger,
        scheduled,
        entry.cu_limit,
        priority_fee_micro_lamports,
    );
    let msg = Message::new_with_blockhash(&ixs, Some(&cranker.pubkey()), &blockhash);
    let tx = Transaction::new(&[cranker], msg, blockhash);
    // Preflight catches reverts before the leader charges fees, but also
    // hides failures (no on-chain sig). Operators can opt into
    // `skip_preflight = true` to land failing txs on-chain for debugging.
    let signature = rpc
        .send_transaction_with_config(
            &tx,
            RpcSendTransactionConfig {
                skip_preflight,
                max_retries: Some(5),
                preflight_commitment: Some(CommitmentLevel::Processed),
                ..Default::default()
            },
        )
        .map_err(|e| {
            metrics::metrics()
                .rpc_errors_total
                .with_label_values(&["send_transaction"])
                .inc();
            anyhow::Error::new(e).context("send_transaction")
        })?;

    // With `skip_preflight = true`, the RPC returns once it accepts the
    // packet — execution outcome isn't reflected in `Ok(_)`. Poll the
    // signature so deterministic on-chain reverts surface as `Err` and the
    // caller's failure/backoff bookkeeping treats them like preflight
    // failures. With preflight on, the simulation already covers this and
    // the extra round-trip is unnecessary.
    if skip_preflight {
        confirm_or_fail(rpc, &signature)?;
    }
    Ok(signature)
}

/// Poll `signature` until the cluster reports a status or the timeout
/// elapses. An on-chain `Err(_)` becomes our `Err`. A `None` (not seen)
/// also becomes `Err` so callers throttle dropped txs the same as failures
/// — better to back off and retry next slot than to retransmit a doomed
/// crank every cooldown.
fn confirm_or_fail(rpc: &RpcClient, signature: &Signature) -> Result<()> {
    let timeout = skip_preflight_confirm_timeout();
    let deadline = Instant::now() + timeout;
    loop {
        match rpc.get_signature_status(signature) {
            Ok(Some(Ok(()))) => return Ok(()),
            Ok(Some(Err(tx_err))) => {
                metrics::metrics()
                    .rpc_errors_total
                    .with_label_values(&["on_chain_err"])
                    .inc();
                return Err(anyhow!("tx {signature} reverted on-chain: {tx_err:?}"));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(anyhow!("tx {signature} not observed within {timeout:?}"));
                }
                thread::sleep(skip_preflight_poll_interval());
            }
            Err(e) => {
                metrics::metrics()
                    .rpc_errors_total
                    .with_label_values(&["get_signature_status"])
                    .inc();
                return Err(anyhow::Error::new(e).context("get_signature_status"));
            }
        }
    }
}

/// Submit a `Close`. The cranker keeps the `CRANKER_REWARD` bounty; the
/// remaining rent goes to `entry.authority` if set, otherwise to the cranker
/// (on-chain anti-grief check in close.rs).
///
/// Permissionless on the base program. The ephemeral one additionally gates an
/// owned crank's `Close` to its authority, so in that mode callers must have
/// checked [`CrankEntry::close_reporter_allowed`] first — the cranker signs as
/// `reporter`, and a Close it isn't authorized for reverts every time.
pub fn fire_close(
    rpc: &RpcClient,
    cranker: &Keypair,
    entry: &CrankEntry,
    priority_fee_micro_lamports: u64,
) -> Result<Signature> {
    // Refund recipient: the authority if set (anti-grief binds it on-chain),
    // otherwise the cranker itself.
    let recipient = if entry.authority == [0u8; 32] {
        cranker.pubkey()
    } else {
        Pubkey::new_from_array(entry.authority)
    };
    let close = if crate::mode::is_ephemeral() {
        ix::ephemeral::close(cranker.pubkey(), entry.pubkey, recipient)
    } else {
        ix::base::close(cranker.pubkey(), entry.pubkey, recipient)
    };
    let blockhash = rpc.get_latest_blockhash().map_err(|e| {
        metrics::metrics()
            .rpc_errors_total
            .with_label_values(&["get_latest_blockhash"])
            .inc();
        anyhow::Error::new(e).context("latest_blockhash")
    })?;
    let mut ixs: Vec<Instruction> = Vec::with_capacity(2);
    if priority_fee_micro_lamports > 0 {
        ixs.push(set_compute_unit_price(priority_fee_micro_lamports));
    }
    ixs.push(close);
    let msg = Message::new_with_blockhash(&ixs, Some(&cranker.pubkey()), &blockhash);
    let tx = Transaction::new(&[cranker], msg, blockhash);
    rpc.send_transaction_with_config(
        &tx,
        RpcSendTransactionConfig {
            skip_preflight: false,
            max_retries: Some(5),
            preflight_commitment: Some(CommitmentLevel::Processed),
            ..Default::default()
        },
    )
    .map_err(|e| {
        metrics::metrics()
            .rpc_errors_total
            .with_label_values(&["send_transaction"])
            .inc();
        anyhow::Error::new(e).context("send_transaction")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cranker_emits_only_compute_settings_trigger_and_schedule() {
        let trigger = ix::base::trigger(Pubkey::new_unique(), Pubkey::new_unique());
        let scheduled = Instruction {
            program_id: Pubkey::new_unique(),
            accounts: vec![],
            data: vec![42],
        };
        let actual = trigger_instructions(trigger.clone(), vec![scheduled.clone()], 321_000, 100);
        assert_eq!(
            actual,
            [
                set_compute_unit_limit(321_000),
                set_compute_unit_price(100),
                trigger,
                scheduled,
            ]
        );
    }
}
