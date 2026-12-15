//! Helpers specific to the ephemeral-rollup crank processors.
//!
//! Ephemeral accounts can be managed by two MagicBlock programs:
//!
//! - the Magic Account program (`EphSystem…`), the current one, driven through
//!   the SDK's [`MagicAccount`] builder;
//! - the legacy Magic program (`Magic111…`), still accepted so clients and
//!   CPI callers built against older `hydra-api` releases keep working.
//!
//! Both take the same `[sponsor, account, vault]` accounts and the same
//! payload; only the instruction discriminators differ.

use ephemeral_rollups_pinocchio::{
    consts::{MAGIC_ACCOUNT_PROGRAM_ID, MAGIC_ACCOUNT_VAULT_ID, MAGIC_PROGRAM_ID},
    magic_accounts::MagicAccount,
};
use pinocchio::{
    cpi::{invoke_signed, Signer},
    error::ProgramError,
    instruction::{InstructionAccount, InstructionView},
    AccountView, ProgramResult,
};

/// Legacy Magic program discriminators (`CreateEphemeralAccount` /
/// `CloseEphemeralAccount`), as used by `ephemeral-rollups-pinocchio` ≤ 0.17.
const LEGACY_CREATE_DISCRIMINATOR: u32 = 12;
const LEGACY_CLOSE_DISCRIMINATOR: u32 = 14;

/// The ephemeral-account CPI target picked by [`check_magic_accounts`].
#[derive(Clone, Copy)]
pub(super) enum MagicCpi {
    /// The Magic Account program (`EphSystem…`).
    MagicAccount,
    /// The legacy Magic program (`Magic111…`).
    Legacy,
}

/// Reject calls that don't reference the real rent vault and one of the two
/// real MagicBlock programs, so the CPI can't be pointed at an impostor.
#[inline(always)]
pub(super) fn check_magic_accounts(
    vault: &AccountView,
    magic_program: &AccountView,
) -> Result<MagicCpi, ProgramError> {
    if vault.address() != &MAGIC_ACCOUNT_VAULT_ID {
        return Err(ProgramError::InvalidAccountData);
    }
    if magic_program.address() == &MAGIC_ACCOUNT_PROGRAM_ID {
        Ok(MagicCpi::MagicAccount)
    } else if magic_program.address() == &MAGIC_PROGRAM_ID {
        Ok(MagicCpi::Legacy)
    } else {
        Err(ProgramError::InvalidAccountData)
    }
}

/// Create `account` as an ephemeral account of `data_len` bytes, rent paid by
/// `sponsor`. `account` must sign (via `signers` when it is a PDA).
pub(super) fn create_ephemeral(
    cpi: MagicCpi,
    sponsor: &AccountView,
    account: &AccountView,
    vault: &AccountView,
    magic_program: &AccountView,
    signers: &[Signer],
    data_len: u32,
) -> ProgramResult {
    match cpi {
        MagicCpi::MagicAccount => MagicAccount::new(sponsor, account, vault, magic_program)
            .with_signers(signers)
            .create(data_len),
        MagicCpi::Legacy => {
            let mut data = [0_u8; 8];
            data[0..4].copy_from_slice(&LEGACY_CREATE_DISCRIMINATOR.to_le_bytes());
            data[4..8].copy_from_slice(&data_len.to_le_bytes());
            invoke_legacy(&data, true, sponsor, account, vault, magic_program, signers)
        }
    }
}

/// Close the ephemeral `account`; the vault rent is refunded to `sponsor`.
pub(super) fn close_ephemeral(
    cpi: MagicCpi,
    sponsor: &AccountView,
    account: &AccountView,
    vault: &AccountView,
    magic_program: &AccountView,
) -> ProgramResult {
    match cpi {
        MagicCpi::MagicAccount => MagicAccount::new(sponsor, account, vault, magic_program).close(),
        MagicCpi::Legacy => invoke_legacy(
            &LEGACY_CLOSE_DISCRIMINATOR.to_le_bytes(),
            false,
            sponsor,
            account,
            vault,
            magic_program,
            &[],
        ),
    }
}

fn invoke_legacy(
    data: &[u8],
    account_is_signer: bool,
    sponsor: &AccountView,
    account: &AccountView,
    vault: &AccountView,
    magic_program: &AccountView,
    signers: &[Signer],
) -> ProgramResult {
    let ix = InstructionView {
        program_id: magic_program.address(),
        data,
        accounts: &[
            InstructionAccount::writable_signer(sponsor.address()),
            InstructionAccount::new(account.address(), true, account_is_signer),
            InstructionAccount::writable(vault.address()),
        ],
    };
    invoke_signed(&ix, &[sponsor, account, vault], signers)
}
