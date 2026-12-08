pub mod claims;
pub use claims::*;

use anchor_lang::prelude::*;

pub const LEDGER: Pubkey = pubkey!("FRz2ek3wDxzvrGqRtbDRZnazhyifvyN7c6k5hXCxv6rm");
const LOADER: Pubkey = pubkey!("BPFLoaderUpgradeab1e11111111111111111111111");
const DLP: Pubkey = pubkey!("DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh");

/// Epoch length shared with the ledger. `devnet-pilot` is the hosted short-epoch pilot build only, never production.
pub const EPOCH_SECONDS: i64 = if cfg!(feature = "devnet-pilot") { 480 } else { 3600 };
pub const GRACE_SECONDS: i64 =
    if cfg!(feature = "devnet-pilot") { 30 } else if cfg!(feature = "local-short-window") { 5 } else { 300 };
pub const LATE_SECONDS: i64 =
    if cfg!(feature = "devnet-pilot") { 120 } else if cfg!(feature = "local-short-window") { 35 } else { 3600 };
pub const SEED_MODE_FALLBACK: u8 = 1;

declare_id!("D3N5zExjAmBcWxjsLM54Azafhm2CR1vYjbKMTAUoRiLV");

#[program]
pub mod botanika_distributor {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    pub fn initialize_distributor(ctx: Context<InitializeDistributor>, publisher: Pubkey, network_id: [u8; 32], reward_mint: Pubkey,
        policy_hash: [u8; 32], book_id: u16, first_epoch: u64, hourly_cap: u64, max_total: u64) -> Result<()> {
        require!(publisher != Pubkey::default() && reward_mint != Pubkey::default() && network_id != [0; 32]
            && policy_hash != [0; 32] && hourly_cap != 0 && max_total >= hourly_cap && first_epoch < u64::MAX, DistributorError::InvalidCommitment);
        ctx.accounts.distributor.set_inner(DistributorConfig { publisher, network_id, reward_mint, policy_hash, book_id,
            first_epoch, hourly_cap, max_total, next_epoch: first_epoch, total_committed: 0, reward_root: [0; 32],
            latest_page_hash: [0; 32] });
        Ok(())
    }

    pub fn prepare_epoch_record(ctx: Context<PrepareEpochRecord>, epoch: u64) -> Result<()> {
        require!(epoch == ctx.accounts.distributor.next_epoch, DistributorError::WrongEpoch);
        ctx.accounts.epoch_record.epoch = epoch;
        Ok(())
    }

    pub fn record_epoch(ctx: Context<RecordEpoch>, commitment: EpochCommitment) -> Result<()> {
        require_escrow(ctx.remaining_accounts)?;
        let record = &mut ctx.accounts.epoch_record;
        require!(record.epoch == commitment.epoch, DistributorError::WrongEpoch);
        if record.status == 1 {
            require!(record.commitment == commitment, DistributorError::InvalidCommitment);
            return Ok(());
        }
        require!(record.status == 0, DistributorError::InvalidCommitment);
        let cfg = &mut ctx.accounts.distributor;
        let finalized_at = Clock::get()?.unix_timestamp;
        cfg.check_commitment(&commitment, finalized_at)?;
        cfg.next_epoch = commitment.epoch.checked_add(1).ok_or(DistributorError::WrongEpoch)?;
        cfg.total_committed = commitment.total;
        cfg.reward_root = commitment.reward_root;
        cfg.latest_page_hash = commitment.page_hash;
        record.status = 1;
        record.commitment = commitment;
        record.finalized_at = finalized_at;
        Ok(())
    }

    pub fn initialize_claim_config(ctx: Context<InitializeClaimConfig>, claim_authority: Pubkey, custody_authority: Pubkey,
        pause_guardian: Pubkey, treasury: Pubkey) -> Result<()> {
        claims::initialize_claim_config_handler(ctx, claim_authority, custody_authority, pause_guardian, treasury)
    }

    pub fn set_claims_paused(ctx: Context<SetClaimsPaused>, paused: bool) -> Result<()> {
        claims::set_claims_paused_handler(ctx, paused)
    }

    pub fn init_claim_user(ctx: Context<InitClaimUser>, user_hash: [u8; 32], kind: u8, wallet: Pubkey) -> Result<()> {
        claims::init_claim_user_handler(ctx, user_hash, kind, wallet)
    }

    pub fn prepare_claim_receipt(ctx: Context<PrepareClaimReceipt>, user_hash: [u8; 32], position_id: u64) -> Result<()> {
        claims::prepare_claim_receipt_handler(ctx, user_hash, position_id)
    }

    pub fn finalize_claim(ctx: Context<FinalizeClaim>, args: FinalizeClaimArgs) -> Result<()> {
        claims::finalize_claim_handler(ctx, args)
    }

    pub fn withdraw_claim(ctx: Context<WithdrawClaim>, user_hash: [u8; 32], position_id: u64, amount: u64) -> Result<()> {
        claims::withdraw_claim_handler(ctx, user_hash, position_id, amount)
    }
}

#[derive(Accounts)]
pub struct InitializeDistributor<'info> {
    #[account(mut)] pub payer: Signer<'info>,
    pub admin: Signer<'info>,
    #[account(seeds = [crate::ID.as_ref()], bump, seeds::program = LOADER,
        constraint = program_data.upgrade_authority_address == Some(admin.key()) @ DistributorError::Unauthorized)]
    pub program_data: Account<'info, ProgramData>,
    #[account(init, payer = payer, space = 8 + DistributorConfig::INIT_SPACE, seeds = [b"distributor"], bump)]
    pub distributor: Account<'info, DistributorConfig>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(epoch: u64)]
pub struct PrepareEpochRecord<'info> {
    #[account(mut)] pub payer: Signer<'info>,
    #[account(address = distributor.publisher @ DistributorError::Unauthorized)] pub publisher: Signer<'info>,
    #[account(seeds = [b"distributor"], bump)] pub distributor: Account<'info, DistributorConfig>,
    #[account(init, payer = payer, space = 8 + EpochRecord::INIT_SPACE, seeds = [b"epoch_record".as_ref(), &epoch.to_le_bytes()], bump)]
    pub epoch_record: Account<'info, EpochRecord>,
    pub system_program: Program<'info, System>,
}

#[derive(Accounts)]
#[instruction(commitment: EpochCommitment)]
pub struct RecordEpoch<'info> {
    #[account(mut, seeds = [b"distributor"], bump)] pub distributor: Account<'info, DistributorConfig>,
    #[account(mut, seeds = [b"epoch_record", &commitment.epoch.to_le_bytes()], bump)] pub epoch_record: Account<'info, EpochRecord>,
}

#[derive(AnchorSerialize, AnchorDeserialize, Clone, Default, InitSpace, PartialEq, Eq)]
pub struct EpochCommitment {
    pub epoch: u64,
    pub book_id: u16,
    pub receipt_count: u16,
    pub page_hash: [u8; 32],
    pub stats_root: [u8; 32],
    pub archive_hash: [u8; 32],
    pub policy_hash: [u8; 32],
    pub ownership_root: [u8; 32],
    pub detail_hash: [u8; 32],
    pub reward_root: [u8; 32],
    pub prev_reward_root: [u8; 32],
    pub total: u64,
    pub r0_count: u16,
    pub revision: u16,
    pub seed_mode: u8,
    pub r0_root: [u8; 32],
    pub prev_page_hash: [u8; 32],
}

#[account]
#[derive(InitSpace)]
pub struct DistributorConfig {
    pub publisher: Pubkey,
    pub network_id: [u8; 32],
    pub reward_mint: Pubkey,
    pub policy_hash: [u8; 32],
    pub book_id: u16,
    pub first_epoch: u64,
    pub hourly_cap: u64,
    pub max_total: u64,
    pub next_epoch: u64,
    pub total_committed: u64,
    pub reward_root: [u8; 32],
    pub latest_page_hash: [u8; 32],
}

impl DistributorConfig {
    pub fn check_commitment(&self, c: &EpochCommitment, now: i64) -> Result<()> {
        let final_at = c.epoch.checked_add(1)
            .and_then(|end| end.checked_mul(EPOCH_SECONDS as u64))
            .and_then(|end| end.checked_add(LATE_SECONDS as u64))
            .ok_or(DistributorError::WrongEpoch)?;
        require!(now >= 0 && now as u64 >= final_at && c.epoch == self.next_epoch && c.epoch >= self.first_epoch,
            DistributorError::WrongEpoch);
        let elapsed = u128::from(c.epoch - self.first_epoch) + 1;
        let cap = (u128::from(self.hourly_cap) * elapsed).min(u128::from(self.max_total));
        require!(c.book_id == self.book_id && c.policy_hash == self.policy_hash && c.prev_reward_root == self.reward_root
            && c.prev_page_hash == self.latest_page_hash && c.page_hash != [0; 32] && c.r0_root != [0; 32]
            && c.seed_mode == SEED_MODE_FALLBACK && c.r0_count <= c.receipt_count
            && c.revision == u16::from(c.r0_count < c.receipt_count)
            && c.receipt_count <= 105 && c.total >= self.total_committed && u128::from(c.total) <= cap
            && ((c.total == 0) == (c.reward_root == [0; 32])) && (c.total != self.total_committed || c.reward_root == self.reward_root),
            DistributorError::InvalidCommitment);
        Ok(())
    }
}

#[account]
#[derive(InitSpace)]
pub struct EpochRecord {
    pub epoch: u64,
    pub status: u8,
    pub commitment: EpochCommitment,
    pub finalized_at: i64,
}

#[error_code]
pub enum DistributorError {
    #[msg("Invalid distributor authority")] Unauthorized,
    #[msg("Invalid Magic Action escrow provenance")] InvalidEscrow,
    #[msg("Epoch is not closed or is out of sequence")] WrongEpoch,
    #[msg("Invalid or conflicting reward commitment")] InvalidCommitment,
}

/// Requires exactly the 3 metas the delegation program injects into a Magic Action:
/// `[ledger program, escrow_auth, escrow signer]`, pinned to the ledger's `[escrow_auth]` and its DLP escrow.
pub(crate) fn require_escrow(remaining: &[AccountInfo]) -> Result<()> {
    let [source, authority, escrow] = remaining else { return err!(DistributorError::InvalidEscrow); };
    let expected_auth = Pubkey::find_program_address(&[b"escrow_auth"], &LEDGER).0;
    let expected_escrow = Pubkey::find_program_address(&[b"balance", expected_auth.as_ref(), &[255]], &DLP).0;
    require!(source.key() == LEDGER && source.executable && authority.key() == expected_auth && escrow.key() == expected_escrow
        && escrow.is_signer, DistributorError::InvalidEscrow);
    Ok(())
}
