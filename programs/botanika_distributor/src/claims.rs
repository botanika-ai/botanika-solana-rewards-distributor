//! Reward claims: base-chain custody of claimed rewards.
//!
//! ```text
//! ER   request_claim (ledger) --commit + Magic Action--> BASE finalize_claim (this crate)
//! BASE finalize_claim : validate the committed ledger `RewardBalance` (owner DLP, state digest, nonce,
//!                       claimed), move the pending amount fund vault -> lock vault, populate the
//!                       prepared `ClaimReceipt` (idempotent per state hash). No Merkle proof here:
//!                       the Merkle-sum witness is verified once, at ER accrual.
//! BASE withdraw_claim : after maturity, lock vault -> receipt beneficiary ATA (self wallet or treasury)
//! ```
//!
//! SPL Token accounts are validated at raw offsets and moved with a hand-encoded classic
//! `TransferChecked`; no `spl-token` / `anchor-spl` dependency.

use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke_signed;
use solana_sha256_hasher::hashv;

use crate::{require_escrow, DistributorConfig, DLP, LEDGER, LOADER};

// ---------------------------------------------------------------- seeds / constants
pub const CLAIM_CONFIG_SEED: &[u8] = b"claim_config";
pub const USER_SEED: &[u8] = b"user";
pub const CLAIM_RECEIPT_SEED: &[u8] = b"claim_receipt";
/// Seed of the ledger `RewardBalance` PDA (owned by `LEDGER`, delegated to DLP while on the ER).
pub const REWARD_BALANCE_SEED: &[u8] = b"reward_balance";
/// Domain of `RewardBalanceState::digest`.
pub const REWARD_BALANCE_DOMAIN: &[u8] = b"BOTANIKA_REWARD_BALANCE_V1";
/// `RewardBalance` account length: 8-byte discriminator + `RewardBalanceState`.
pub const REWARD_BALANCE_ACCOUNT_LEN: usize = 8 + RewardBalanceState::INIT_SPACE;
pub const FUND_AUTHORITY_SEED: &[u8] = b"fund_authority";
pub const LOCK_AUTHORITY_SEED: &[u8] = b"lock_authority";

/// Classic SPL Token program (Token-2022 is rejected on purpose).
pub const TOKEN_PROGRAM_ID: Pubkey = pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
/// Associated Token Account program.
pub const ATA_PROGRAM_ID: Pubkey = pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
pub const REWARD_DECIMALS: u8 = 9;
/// Smallest claim delta / withdrawal (the remainder of a position may be smaller): 100 tokens; 0.001 token in the
/// `low-min-claim` build, which exists for the hosted staging deployment only.
pub const MIN_CLAIM_AMOUNT: u64 = if cfg!(feature = "low-min-claim") { 1_000_000 } else { 100 * 1_000_000_000 };
pub const MAX_PROOF_STEPS: usize = 16;
/// Lock period of this build: 60 days; 300 s on the hosted staging build (`staging-short-lock`), 75 s in the hosted devnet
/// pilot, 35 s in the isolated local E2E binary.
pub const LOCK_SECONDS: i64 = if cfg!(feature = "devnet-pilot") {
    75
} else if cfg!(feature = "local-short-lock") {
    35
} else if cfg!(feature = "staging-short-lock") {
    300
} else {
    60 * 86_400
};

pub const KIND_WALLET: u8 = 0;
pub const KIND_CUSTODIAL: u8 = 1;

const LEAF_DOMAIN: &[u8] = b"BOTANIKA_REWARD_V1";
const MINT_LEN: usize = 82;
const TOKEN_ACCOUNT_LEN: usize = 165;

// ---------------------------------------------------------------- state
#[account]
#[derive(InitSpace)]
pub struct ClaimConfig {
    pub admin: Pubkey,
    pub claim_authority: Pubkey,
    pub custody_authority: Pubkey,
    pub pause_guardian: Pubkey,
    pub treasury: Pubkey,
    pub mint: Pubkey,
    pub total_claimed: u64,
    pub total_withdrawn: u64,
    pub lock_seconds: i64,
    pub paused: bool,
}

#[account]
#[derive(InitSpace)]
pub struct ClaimUser {
    pub user_hash: [u8; 32],
    /// `KIND_WALLET` (self-custody, `wallet` bound) or `KIND_CUSTODIAL` (`wallet` default).
    pub kind: u8,
    pub wallet: Pubkey,
    pub claimed_cumulative: u64,
    pub total_withdrawn: u64,
    pub next_position_id: u64,
}

/// Durable base-chain proof of one payout (152 bytes with discriminator). Allocated empty by
/// `prepare_claim_receipt`, populated once by `finalize_claim`; it is never closed.
#[account]
#[derive(InitSpace)]
pub struct ClaimReceipt {
    pub user: Pubkey,
    pub id: u64,
    pub amount: u64,
    pub withdrawn: u64,
    pub unlock_at: i64,
    /// Wallet (self-custody) or treasury (custodial) pinned at payout; withdrawals pay its ATA.
    pub beneficiary: Pubkey,
    pub source_epoch: u64,
    pub paid_at: i64,
    /// `RewardBalanceState::digest` of the committed ledger state that was paid.
    pub reward_state_hash: [u8; 32],
}

/// Wire state of the ledger `RewardBalance` account (`#[account] RewardBalance { state }`).
/// `pending` is the amount of claim `next_claim_nonce`; `claimed` sums acknowledged payments.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, Default, PartialEq, Eq, InitSpace)]
pub struct RewardBalanceState {
    pub user_hash: [u8; 32],
    pub accrued: u64,
    pub claimed: u64,
    pub pending: u64,
    pub last_settled_epoch: u64,
    pub next_claim_nonce: u64,
}

impl RewardBalanceState {
    /// SHA256(`REWARD_BALANCE_DOMAIN` || user_hash || accrued || claimed || pending || last_settled_epoch
    /// || next_claim_nonce), integers little-endian.
    pub fn digest(&self) -> [u8; 32] {
        hashv(&[
            REWARD_BALANCE_DOMAIN,
            &self.user_hash,
            &self.accrued.to_le_bytes(),
            &self.claimed.to_le_bytes(),
            &self.pending.to_le_bytes(),
            &self.last_settled_epoch.to_le_bytes(),
            &self.next_claim_nonce.to_le_bytes(),
        ])
        .to_bytes()
    }
}

/// Args of the base `finalize_claim` Magic Action.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct FinalizeClaimArgs {
    pub user_hash: [u8; 32],
    pub position_id: u64,
    pub state_hash: [u8; 32],
}

// ---------------------------------------------------------------- witness
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ClaimProofStep {
    pub hash: [u8; 32],
    pub sum: u64,
    /// 0: sibling is the left child, 1: sibling is the right child.
    pub side: u8,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Debug, PartialEq, Eq)]
pub struct ClaimArgs {
    pub user_hash: [u8; 32],
    pub position_id: u64,
    pub cumulative: u64,
    pub epoch: u64,
    pub proof: Vec<ClaimProofStep>,
}

/// Verifies `args` as a Merkle-sum witness of `cumulative` for `user_hash` under the latest
/// confirmed reward root of `distributor`. Used at ER accrual only, never at claim or payout.
pub fn verify_claim(distributor: &DistributorConfig, args: &ClaimArgs) -> Result<()> {
    let latest = distributor.next_epoch.checked_sub(1).ok_or(ClaimError::InvalidProof)?;
    require!(
        distributor.next_epoch > distributor.first_epoch
            && args.epoch == latest
            && distributor.total_committed > 0
            && distributor.reward_root != [0; 32]
            && args.user_hash != [0; 32]
            && args.cumulative > 0
            && args.cumulative <= distributor.total_committed
            && args.proof.len() <= MAX_PROOF_STEPS,
        ClaimError::InvalidProof
    );
    let mut hash = hashv(&[
        &[0u8],
        LEAF_DOMAIN,
        &distributor.network_id,
        crate::ID.as_ref(),
        distributor.reward_mint.as_ref(),
        &args.user_hash,
        &args.cumulative.to_le_bytes(),
    ])
    .to_bytes();
    let mut sum = args.cumulative;
    for step in &args.proof {
        let (lh, ls, rh, rs) = match step.side {
            0 => (step.hash, step.sum, hash, sum),
            1 => (hash, sum, step.hash, step.sum),
            _ => return err!(ClaimError::InvalidProof),
        };
        hash = hashv(&[&[1u8], &lh, &ls.to_le_bytes(), &rh, &rs.to_le_bytes()]).to_bytes();
        sum = ls.checked_add(rs).ok_or(ClaimError::InvalidProof)?;
    }
    require!(hash == distributor.reward_root && sum == distributor.total_committed, ClaimError::InvalidProof);
    Ok(())
}

/// Newly claimable amount: positive and at least `MIN_CLAIM_AMOUNT`.
pub fn claim_delta(claimed_cumulative: u64, cumulative: u64) -> Result<u64> {
    let delta = cumulative.checked_sub(claimed_cumulative).ok_or(ClaimError::NothingToClaim)?;
    require!(delta > 0, ClaimError::NothingToClaim);
    require!(delta >= MIN_CLAIM_AMOUNT, ClaimError::AmountTooSmall);
    Ok(delta)
}

// ---------------------------------------------------------------- addresses
pub fn claim_config_address() -> Pubkey {
    Pubkey::find_program_address(&[CLAIM_CONFIG_SEED], &crate::ID).0
}

pub fn claim_user_address(user_hash: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[USER_SEED, user_hash.as_ref()], &crate::ID).0
}

pub fn claim_receipt_address(user: &Pubkey, position_id: u64) -> Pubkey {
    Pubkey::find_program_address(&[CLAIM_RECEIPT_SEED, user.as_ref(), &position_id.to_le_bytes()], &crate::ID).0
}

/// Ledger `RewardBalance` PDA of `user_hash`.
pub fn reward_balance_address(user_hash: &[u8; 32]) -> Pubkey {
    Pubkey::find_program_address(&[REWARD_BALANCE_SEED, user_hash.as_ref()], &LEDGER).0
}

pub fn fund_authority_address() -> Pubkey {
    Pubkey::find_program_address(&[FUND_AUTHORITY_SEED], &crate::ID).0
}

pub fn lock_authority_address() -> Pubkey {
    Pubkey::find_program_address(&[LOCK_AUTHORITY_SEED], &crate::ID).0
}

pub fn associated_token_address(owner: &Pubkey, mint: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[owner.as_ref(), TOKEN_PROGRAM_ID.as_ref(), mint.as_ref()], &ATA_PROGRAM_ID).0
}

/// Accounts of `finalize_claim` before the readonly `balance` ([`reward_balance_address`]) that the caller
/// appends, and before the 3 DLP metas the delegation program appends, in instruction order, as
/// `(address, writable)`:
/// distributor, claim_config, user, receipt, mint, fund_vault, lock_vault, fund_authority, token_program.
pub fn finalize_claim_accounts(mint: &Pubkey, user_hash: &[u8; 32], position_id: u64) -> [(Pubkey, bool); 9] {
    let user = claim_user_address(user_hash);
    [
        (Pubkey::find_program_address(&[b"distributor"], &crate::ID).0, false),
        (claim_config_address(), true),
        (user, true),
        (claim_receipt_address(&user, position_id), true),
        (*mint, false),
        (associated_token_address(&fund_authority_address(), mint), true),
        (associated_token_address(&lock_authority_address(), mint), true),
        (fund_authority_address(), false),
        (TOKEN_PROGRAM_ID, false),
    ]
}

// ---------------------------------------------------------------- raw SPL helpers
fn coption_none(d: &[u8], at: usize) -> bool {
    d[at..at + 4] == [0, 0, 0, 0]
}

/// Classic SPL mint, initialized, 9 decimals, no freeze authority.
fn check_mint(ai: &AccountInfo) -> Result<()> {
    require_keys_eq!(*ai.owner, TOKEN_PROGRAM_ID, ClaimError::InvalidMint);
    let d = ai.try_borrow_data()?;
    require!(d.len() == MINT_LEN && d[45] == 1 && d[44] == REWARD_DECIMALS && coption_none(&d, 46), ClaimError::InvalidMint);
    Ok(())
}

/// Initialized (not frozen) classic token account of `mint` held by `owner`; returns its balance.
/// `vault` additionally rejects a delegate and a close authority.
fn token_balance(ai: &AccountInfo, mint: &Pubkey, owner: &Pubkey, vault: bool) -> Result<u64> {
    require_keys_eq!(*ai.owner, TOKEN_PROGRAM_ID, ClaimError::InvalidTokenAccount);
    let d = ai.try_borrow_data()?;
    require!(
        d.len() == TOKEN_ACCOUNT_LEN
            && &d[0..32] == mint.as_ref()
            && &d[32..64] == owner.as_ref()
            && d[108] == 1
            && (!vault || (coption_none(&d, 72) && coption_none(&d, 129))),
        ClaimError::InvalidTokenAccount
    );
    let mut amount = [0u8; 8];
    amount.copy_from_slice(&d[64..72]);
    Ok(u64::from_le_bytes(amount))
}

/// SPL `TransferChecked` (instruction 12) signed by a PDA authority.
fn transfer_checked<'a>(
    token_program: &AccountInfo<'a>,
    source: &AccountInfo<'a>,
    mint: &AccountInfo<'a>,
    destination: &AccountInfo<'a>,
    authority: &AccountInfo<'a>,
    amount: u64,
    authority_seeds: &[&[u8]],
) -> Result<()> {
    let mut data = Vec::with_capacity(10);
    data.push(12u8);
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(REWARD_DECIMALS);
    let ix = Instruction {
        program_id: TOKEN_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(*source.key, false),
            AccountMeta::new_readonly(*mint.key, false),
            AccountMeta::new(*destination.key, false),
            AccountMeta::new_readonly(*authority.key, true),
        ],
        data,
    };
    invoke_signed(
        &ix,
        &[source.clone(), mint.clone(), destination.clone(), authority.clone(), token_program.clone()],
        &[authority_seeds],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- initialize_claim_config
#[derive(Accounts)]
pub struct InitializeClaimConfig<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    pub admin: Signer<'info>,
    #[account(seeds = [crate::ID.as_ref()], bump, seeds::program = LOADER,
        constraint = program_data.upgrade_authority_address == Some(admin.key()) @ ClaimError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
    #[account(seeds = [b"distributor"], bump)]
    pub distributor: Account<'info, DistributorConfig>,
    /// CHECK: pinned to the distributor reward mint and validated as a classic SPL mint.
    #[account(address = distributor.reward_mint @ ClaimError::InvalidMint)]
    pub mint: UncheckedAccount<'info>,
    #[account(init, payer = payer, space = 8 + ClaimConfig::INIT_SPACE, seeds = [CLAIM_CONFIG_SEED], bump)]
    pub config: Account<'info, ClaimConfig>,
    pub system_program: Program<'info, System>,
}

pub fn initialize_claim_config_handler(
    ctx: Context<InitializeClaimConfig>,
    claim_authority: Pubkey,
    custody_authority: Pubkey,
    pause_guardian: Pubkey,
    treasury: Pubkey,
) -> Result<()> {
    let zero = Pubkey::default();
    require!(
        claim_authority != zero && custody_authority != zero && pause_guardian != zero && treasury != zero,
        ClaimError::InvalidConfig
    );
    check_mint(&ctx.accounts.mint.to_account_info())?;
    ctx.accounts.config.set_inner(ClaimConfig {
        admin: ctx.accounts.admin.key(),
        claim_authority,
        custody_authority,
        pause_guardian,
        treasury,
        mint: ctx.accounts.mint.key(),
        total_claimed: 0,
        total_withdrawn: 0,
        lock_seconds: LOCK_SECONDS,
        paused: false,
    });
    Ok(())
}

// ---------------------------------------------------------------- set_claims_paused
#[derive(Accounts)]
pub struct SetClaimsPaused<'info> {
    pub authority: Signer<'info>,
    #[account(mut, seeds = [CLAIM_CONFIG_SEED], bump)]
    pub config: Account<'info, ClaimConfig>,
}

/// Pause: guardian or admin. Unpause: admin only. Mature withdrawals are never paused.
pub fn set_claims_paused_handler(ctx: Context<SetClaimsPaused>, paused: bool) -> Result<()> {
    let cfg = &mut ctx.accounts.config;
    let who = ctx.accounts.authority.key();
    require!(who == cfg.admin || (paused && who == cfg.pause_guardian), ClaimError::Unauthorized);
    cfg.paused = paused;
    Ok(())
}

// ---------------------------------------------------------------- init_claim_user
#[derive(Accounts)]
#[instruction(user_hash: [u8; 32], kind: u8, wallet: Pubkey)]
pub struct InitClaimUser<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(address = config.claim_authority @ ClaimError::Unauthorized)]
    pub claim_authority: Signer<'info>,
    #[account(seeds = [CLAIM_CONFIG_SEED], bump)]
    pub config: Account<'info, ClaimConfig>,
    #[account(init, payer = payer, space = 8 + ClaimUser::INIT_SPACE, seeds = [USER_SEED, user_hash.as_ref()], bump)]
    pub user: Account<'info, ClaimUser>,
    pub system_program: Program<'info, System>,
}

pub fn init_claim_user_handler(ctx: Context<InitClaimUser>, user_hash: [u8; 32], kind: u8, wallet: Pubkey) -> Result<()> {
    require!(user_hash != [0; 32], ClaimError::InvalidUser);
    match kind {
        KIND_WALLET => require!(wallet != Pubkey::default() && wallet.is_on_curve(), ClaimError::InvalidUser),
        KIND_CUSTODIAL => require!(wallet == Pubkey::default(), ClaimError::InvalidUser),
        _ => return err!(ClaimError::InvalidUser),
    }
    ctx.accounts.user.set_inner(ClaimUser {
        user_hash,
        kind,
        wallet,
        claimed_cumulative: 0,
        total_withdrawn: 0,
        next_position_id: 0,
    });
    Ok(())
}

// ---------------------------------------------------------------- prepare_claim_receipt
#[derive(Accounts)]
#[instruction(user_hash: [u8; 32], position_id: u64)]
pub struct PrepareClaimReceipt<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    #[account(seeds = [USER_SEED, user_hash.as_ref()], bump)]
    pub user: Account<'info, ClaimUser>,
    #[account(init, payer = payer, space = 8 + ClaimReceipt::INIT_SPACE,
        seeds = [CLAIM_RECEIPT_SEED, user.key().as_ref(), &position_id.to_le_bytes()], bump)]
    pub receipt: Account<'info, ClaimReceipt>,
    pub system_program: Program<'info, System>,
}

/// Allocates the (empty) receipt of the user's current id; `finalize_claim` only populates it.
pub fn prepare_claim_receipt_handler(ctx: Context<PrepareClaimReceipt>, _user_hash: [u8; 32], position_id: u64) -> Result<()> {
    require!(position_id == ctx.accounts.user.next_position_id, ClaimError::WrongPositionId);
    ctx.accounts.receipt.set_inner(ClaimReceipt {
        user: ctx.accounts.user.key(),
        id: position_id,
        amount: 0,
        withdrawn: 0,
        unlock_at: 0,
        beneficiary: Pubkey::default(),
        source_epoch: 0,
        paid_at: 0,
        reward_state_hash: [0; 32],
    });
    Ok(())
}

// ---------------------------------------------------------------- finalize_claim (Magic Action target)
#[derive(Accounts)]
#[instruction(args: FinalizeClaimArgs)]
pub struct FinalizeClaim<'info> {
    #[account(seeds = [b"distributor"], bump)]
    pub distributor: Account<'info, DistributorConfig>,
    #[account(mut, seeds = [CLAIM_CONFIG_SEED], bump)]
    pub claim_config: Account<'info, ClaimConfig>,
    #[account(mut, seeds = [USER_SEED, args.user_hash.as_ref()], bump)]
    pub user: Account<'info, ClaimUser>,
    #[account(mut, seeds = [CLAIM_RECEIPT_SEED, user.key().as_ref(), &args.position_id.to_le_bytes()], bump)]
    pub receipt: Account<'info, ClaimReceipt>,
    /// CHECK: pinned to the configured mint, validated as a classic SPL mint.
    #[account(address = claim_config.mint @ ClaimError::InvalidMint)]
    pub mint: UncheckedAccount<'info>,
    /// CHECK: canonical ATA of `fund_authority`; validated as an SPL token account.
    #[account(mut, address = associated_token_address(&fund_authority.key(), &mint.key()) @ ClaimError::InvalidTokenAccount)]
    pub fund_vault: UncheckedAccount<'info>,
    /// CHECK: canonical ATA of the lock authority PDA; validated as an SPL token account.
    #[account(mut, address = associated_token_address(&lock_authority_address(), &mint.key()) @ ClaimError::InvalidTokenAccount)]
    pub lock_vault: UncheckedAccount<'info>,
    /// CHECK: PDA that owns the fund vault and signs the transfer.
    #[account(seeds = [FUND_AUTHORITY_SEED], bump)]
    pub fund_authority: UncheckedAccount<'info>,
    /// CHECK: classic SPL Token program.
    #[account(address = TOKEN_PROGRAM_ID)]
    pub token_program: UncheckedAccount<'info>,
    /// CHECK: ledger `RewardBalance` PDA of the user, delegated (owner DLP); address, owner, discriminator,
    /// length and state digest are validated in the handler.
    #[account(address = reward_balance_address(&args.user_hash) @ ClaimError::InvalidBalance)]
    pub balance: UncheckedAccount<'info>,
}

/// The committed (base-visible) `RewardBalance` state of `user_hash`.
fn read_committed_balance(ai: &AccountInfo) -> Result<RewardBalanceState> {
    require_keys_eq!(*ai.owner, DLP, ClaimError::InvalidBalance);
    let d = ai.try_borrow_data()?;
    require!(
        d.len() == REWARD_BALANCE_ACCOUNT_LEN && d[..8] == hashv(&[b"account:RewardBalance"]).to_bytes()[..8],
        ClaimError::InvalidBalance
    );
    RewardBalanceState::deserialize(&mut &d[8..]).map_err(|_| error!(ClaimError::InvalidBalance))
}

/// Pays the pending amount of the committed balance into the lock vault and records the receipt.
/// Remaining accounts: exactly the 3 metas injected by the delegation program
/// (`[ledger program, escrow_auth, escrow signer]`).
pub fn finalize_claim_handler(ctx: Context<FinalizeClaim>, args: FinalizeClaimArgs) -> Result<()> {
    require_escrow(ctx.remaining_accounts)?;
    let fund_bump = ctx.bumps.fund_authority;
    let a = &mut *ctx.accounts;

    let user_key = a.user.key();
    require!(a.receipt.user == user_key && a.receipt.id == args.position_id, ClaimError::InvalidReceipt);

    // Exact replay of an applied payout: nothing to do, no CPI. Any other request for it is rejected.
    if a.receipt.amount > 0 {
        require!(a.receipt.reward_state_hash == args.state_hash, ClaimError::InvalidReceipt);
        return Ok(());
    }
    require!(
        a.receipt.withdrawn == 0
            && a.receipt.beneficiary == Pubkey::default()
            && a.receipt.paid_at == 0
            && a.receipt.reward_state_hash == [0; 32],
        ClaimError::InvalidReceipt
    );

    require!(!a.claim_config.paused, ClaimError::ClaimsPaused);
    require_keys_eq!(a.claim_config.mint, a.distributor.reward_mint, ClaimError::InvalidMint);

    let state = read_committed_balance(&a.balance.to_account_info())?;
    require!(state.digest() == args.state_hash, ClaimError::BalanceMismatch);
    require!(
        state.user_hash == args.user_hash
            && args.position_id == state.next_claim_nonce
            && args.position_id == a.user.next_position_id
            && state.claimed == a.user.claimed_cumulative,
        ClaimError::BalanceMismatch
    );
    let target = state.claimed.checked_add(state.pending).ok_or(ClaimError::Overflow)?;
    require!(
        target == state.accrued
            && state.accrued <= a.distributor.total_committed
            && state.last_settled_epoch >= a.distributor.first_epoch
            && state.last_settled_epoch < a.distributor.next_epoch,
        ClaimError::InvalidBalance
    );

    let delta = claim_delta(state.claimed, target)?;
    let total_claimed = a.claim_config.total_claimed.checked_add(delta).ok_or(ClaimError::Overflow)?;
    require!(total_claimed <= a.distributor.total_committed, ClaimError::ExceedsCommitted);
    let next_position_id = a.user.next_position_id.checked_add(1).ok_or(ClaimError::Overflow)?;
    let now = Clock::get()?.unix_timestamp;
    // `ClaimConfig.lock_seconds` is fixed when the config is created; a build with a shorter `LOCK_SECONDS` (staging) must
    // apply it to a config created by an earlier build, so the build's period caps the stored one.
    let lock_seconds = a.claim_config.lock_seconds.min(LOCK_SECONDS);
    let unlock_at = now.checked_add(lock_seconds).ok_or(ClaimError::Overflow)?;
    let beneficiary = match a.user.kind {
        KIND_WALLET => a.user.wallet,
        KIND_CUSTODIAL => a.claim_config.treasury,
        _ => return err!(ClaimError::InvalidUser),
    };

    let mint_ai = a.mint.to_account_info();
    check_mint(&mint_ai)?;
    let mint = a.mint.key();
    let fund_ai = a.fund_vault.to_account_info();
    let lock_ai = a.lock_vault.to_account_info();
    let fund_balance = token_balance(&fund_ai, &mint, &a.fund_authority.key(), true)?;
    let lock_balance = token_balance(&lock_ai, &mint, &lock_authority_address(), true)?;
    let outstanding = a.claim_config.total_claimed.checked_sub(a.claim_config.total_withdrawn).ok_or(ClaimError::Overflow)?;
    require!(lock_balance >= outstanding, ClaimError::LockUndercollateralized);
    require!(fund_balance >= delta, ClaimError::InsufficientFunds);

    transfer_checked(
        &a.token_program.to_account_info(),
        &fund_ai,
        &mint_ai,
        &lock_ai,
        &a.fund_authority.to_account_info(),
        delta,
        &[FUND_AUTHORITY_SEED, &[fund_bump]],
    )?;

    a.receipt.amount = delta;
    a.receipt.unlock_at = unlock_at;
    a.receipt.beneficiary = beneficiary;
    a.receipt.source_epoch = state.last_settled_epoch;
    a.receipt.paid_at = now;
    a.receipt.reward_state_hash = args.state_hash;
    a.user.claimed_cumulative = target;
    a.user.next_position_id = next_position_id;
    a.claim_config.total_claimed = total_claimed;
    Ok(())
}

// ---------------------------------------------------------------- withdraw_claim
#[derive(Accounts)]
#[instruction(user_hash: [u8; 32], position_id: u64, amount: u64)]
pub struct WithdrawClaim<'info> {
    pub actor: Signer<'info>,
    #[account(mut, seeds = [CLAIM_CONFIG_SEED], bump)]
    pub config: Account<'info, ClaimConfig>,
    #[account(mut, seeds = [USER_SEED, user_hash.as_ref()], bump)]
    pub user: Account<'info, ClaimUser>,
    #[account(mut, seeds = [CLAIM_RECEIPT_SEED, user.key().as_ref(), &position_id.to_le_bytes()], bump)]
    pub receipt: Account<'info, ClaimReceipt>,
    /// CHECK: pinned to the configured mint, validated as a classic SPL mint.
    #[account(address = config.mint @ ClaimError::InvalidMint)]
    pub mint: UncheckedAccount<'info>,
    /// CHECK: canonical ATA of the lock authority PDA; validated as an SPL token account.
    #[account(mut, address = associated_token_address(&lock_authority.key(), &mint.key()) @ ClaimError::InvalidTokenAccount)]
    pub lock_vault: UncheckedAccount<'info>,
    /// CHECK: canonical ATA of the receipt beneficiary (wallet or treasury), checked in the handler.
    #[account(mut)]
    pub destination: UncheckedAccount<'info>,
    /// CHECK: PDA that owns the lock vault and signs the transfer.
    #[account(seeds = [LOCK_AUTHORITY_SEED], bump)]
    pub lock_authority: UncheckedAccount<'info>,
    /// CHECK: classic SPL Token program.
    #[account(address = TOKEN_PROGRAM_ID)]
    pub token_program: UncheckedAccount<'info>,
}

pub fn withdraw_claim_handler(ctx: Context<WithdrawClaim>, _user_hash: [u8; 32], position_id: u64, amount: u64) -> Result<()> {
    let lock_bump = ctx.bumps.lock_authority;
    let a = &mut *ctx.accounts;

    // Holder: bound wallet for self-custody, configured custody signer otherwise.
    let actor = a.actor.key();
    match a.user.kind {
        KIND_WALLET => require_keys_eq!(actor, a.user.wallet, ClaimError::Unauthorized),
        KIND_CUSTODIAL => require_keys_eq!(actor, a.config.custody_authority, ClaimError::Unauthorized),
        _ => return err!(ClaimError::InvalidUser),
    }
    let user_key = a.user.key();
    require!(a.receipt.user == user_key && a.receipt.id == position_id && a.receipt.amount > 0, ClaimError::InvalidReceipt);
    // Paid to the beneficiary pinned at payout.
    let owner = a.receipt.beneficiary;
    let mint = a.mint.key();
    require_keys_eq!(a.destination.key(), associated_token_address(&owner, &mint), ClaimError::InvalidDestination);

    let remaining = a.receipt.amount.checked_sub(a.receipt.withdrawn).ok_or(ClaimError::Overflow)?;
    require!(amount > 0 && amount <= remaining, ClaimError::InvalidAmount);
    require!(amount >= MIN_CLAIM_AMOUNT || amount == remaining, ClaimError::AmountTooSmall);
    require!(Clock::get()?.unix_timestamp >= a.receipt.unlock_at, ClaimError::NotMature);

    let mint_ai = a.mint.to_account_info();
    check_mint(&mint_ai)?;
    let lock_ai = a.lock_vault.to_account_info();
    let dest_ai = a.destination.to_account_info();
    let lock_balance = token_balance(&lock_ai, &mint, &a.lock_authority.key(), true)?;
    token_balance(&dest_ai, &mint, &owner, false)?;
    require!(lock_balance >= amount, ClaimError::LockUndercollateralized);

    let receipt_withdrawn = a.receipt.withdrawn.checked_add(amount).ok_or(ClaimError::Overflow)?;
    let user_withdrawn = a.user.total_withdrawn.checked_add(amount).ok_or(ClaimError::Overflow)?;
    let total_withdrawn = a.config.total_withdrawn.checked_add(amount).ok_or(ClaimError::Overflow)?;
    require!(total_withdrawn <= a.config.total_claimed, ClaimError::Overflow);

    transfer_checked(
        &a.token_program.to_account_info(),
        &lock_ai,
        &mint_ai,
        &dest_ai,
        &a.lock_authority.to_account_info(),
        amount,
        &[LOCK_AUTHORITY_SEED, &[lock_bump]],
    )?;

    a.receipt.withdrawn = receipt_withdrawn;
    a.user.total_withdrawn = user_withdrawn;
    a.config.total_withdrawn = total_withdrawn;
    Ok(())
}

// ---------------------------------------------------------------- errors
#[error_code(offset = 100)]
pub enum ClaimError {
    #[msg("Unauthorized claim authority")] Unauthorized,
    #[msg("Invalid claim configuration")] InvalidConfig,
    #[msg("Claims are paused")] ClaimsPaused,
    #[msg("Invalid Merkle-sum claim witness")] InvalidProof,
    #[msg("Invalid reward mint")] InvalidMint,
    #[msg("Invalid SPL token account")] InvalidTokenAccount,
    #[msg("Invalid claim user")] InvalidUser,
    #[msg("Invalid claim receipt")] InvalidReceipt,
    #[msg("Position id is not the user's current id")] WrongPositionId,
    #[msg("Nothing new to claim")] NothingToClaim,
    #[msg("Amount below the minimum")] AmountTooSmall,
    #[msg("Claims exceed the committed total")] ExceedsCommitted,
    #[msg("Fund vault cannot cover the claim")] InsufficientFunds,
    #[msg("Lock vault does not cover outstanding positions")] LockUndercollateralized,
    #[msg("Invalid withdrawal amount")] InvalidAmount,
    #[msg("Withdrawal destination is not the canonical ATA")] InvalidDestination,
    #[msg("Position is still locked")] NotMature,
    #[msg("Arithmetic overflow")] Overflow,
    #[msg("Reward balance account is invalid or not delegated")] InvalidBalance,
    #[msg("Committed reward balance does not match the claim")] BalanceMismatch,
}
