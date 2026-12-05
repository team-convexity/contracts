use soroban_sdk::{contracttype, token, Address, BytesN, Env, Symbol};

use crate::{check_paused, funded_cash::persist, require_owner, ContractError, CASH_CUSTODY_SCOPE_KEY};

pub(crate) mod migration;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeCustody {
    pub token: Address,
    pub wallet: Address,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Custody {
    External,
    Native(NativeCustody),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerPolicy {
    pub asset: BytesN<32>,
    pub allocator: Address,
    pub settler: Address,
    pub custody: Custody,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LedgerBalance {
    pub available: u128,
    pub reserved: u128,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LedgerTotals {
    pub available: u128,
    pub allowance_reserved: u128,
    pub project_reserved: u128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BalanceSource {
    Project,
    Account(BytesN<32>),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayoutInstruction {
    pub account: BalanceSource,
    pub amount: u128,
    pub fee_limit: u128,
    pub destination: BytesN<32>,
    pub native_recipient: Option<Address>,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PayoutState {
    Reserved,
    Settled,
    Released,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PayoutEvidence {
    Pending,
    Verified(BytesN<32>),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerPayout {
    pub instruction: PayoutInstruction,
    pub state: PayoutState,
    pub fee: u128,
    pub evidence: PayoutEvidence,
}

#[contracttype]
#[derive(Clone)]
enum LedgerKey {
    Policy(u64),
    Custody(Address, Address),
    Account(u64, BytesN<32>),
    Totals(u64),
    Operation(u64, BytesN<32>),
    PayoutSpent(u64, BytesN<32>),
    Migration(u64),
    MigrationBatch(u64, u32),
    MigrationCustody(u64),
    MigrationPoolFloor(u64),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerEntry {
    pub credit: BytesN<32>,
    pub debit: BalanceSource,
    pub amount: u128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
enum Operation {
    Allocation(LedgerEntry),
    Claim(LedgerEntry),
    Payout(LedgerPayout),
}

const VERSION: u32 = 2;

fn add(a: u128, b: u128) -> Result<u128, ContractError> {
    a.checked_add(b).ok_or(ContractError::InvalidInput)
}

fn subtract(a: u128, b: u128) -> Result<u128, ContractError> {
    a.checked_sub(b).ok_or(ContractError::InsufficientFunds)
}

fn require_amount(amount: u128) -> Result<(), ContractError> {
    if amount == 0 || amount > i128::MAX as u128 {
        return Err(ContractError::InvalidInput);
    }
    Ok(())
}

fn require_backing(env: &Env, custody: &Custody, totals: &LedgerTotals) -> Result<(), ContractError> {
    if let Custody::Native(custody) = custody {
        let committed = add(
            add(totals.available, totals.allowance_reserved)?,
            totals.project_reserved,
        )?;
        let balance = token::Client::new(env, &custody.token).balance(&custody.wallet);
        if u128::try_from(balance).unwrap_or_default() < committed {
            return Err(ContractError::InsufficientFunds);
        }
    }
    Ok(())
}

pub(crate) fn require_legacy(env: &Env, project: u64) -> Result<(), ContractError> {
    if env.storage().persistent().has(&LedgerKey::Policy(project)) {
        return Err(ContractError::InvalidInput);
    }
    Ok(())
}

pub(crate) fn policy(env: &Env, project: u64) -> Result<LedgerPolicy, ContractError> {
    env.storage()
        .persistent()
        .get(&LedgerKey::Policy(project))
        .ok_or(ContractError::InvalidProjectId)
}

fn active_policy(env: &Env, project: u64) -> Result<LedgerPolicy, ContractError> {
    migration::require_complete(env, project)?;
    policy(env, project)
}

pub(crate) fn native_custody_is_bound(env: &Env, token: &Address, wallet: &Address) -> bool {
    env.storage()
        .persistent()
        .has(&LedgerKey::Custody(token.clone(), wallet.clone()))
}

pub(crate) fn register(
    env: &Env,
    owner: &Address,
    project: u64,
    new: LedgerPolicy,
) -> Result<(), ContractError> {
    require_owner(env, owner)?;
    migration::require_complete(env, project)?;
    register_policy(env, project, new)
}

fn register_policy(env: &Env, project: u64, new: LedgerPolicy) -> Result<(), ContractError> {
    if project == 0 || new.allocator == new.settler {
        return Err(ContractError::InvalidInput);
    }

    let key = LedgerKey::Policy(project);
    let storage = env.storage().persistent();
    if let Some(existing) = storage.get::<_, LedgerPolicy>(&key) {
        // Asset and custody cannot change. Owner can rotate service signers.
        if existing.asset != new.asset || existing.custody != new.custody {
            return Err(ContractError::InvalidInput);
        }
    } else if let Custody::Native(custody) = &new.custody {
        if custody.token == custody.wallet || custody.wallet == env.current_contract_address() {
            return Err(ContractError::InvalidInput);
        }
        let legacy_key = (
            Symbol::new(env, CASH_CUSTODY_SCOPE_KEY),
            custody.token.clone(),
            custody.wallet.clone(),
        );
        if let Some((legacy_project, _)) = storage.get::<_, (u64, soroban_sdk::String)>(&legacy_key) {
            if legacy_project != project {
                return Err(ContractError::InvalidInput);
            }
        }
        custody.wallet.require_auth();
        let binding = LedgerKey::Custody(custody.token.clone(), custody.wallet.clone());
        if storage.has(&binding) {
            return Err(ContractError::InvalidInput);
        }
        persist(env, &binding, &project);
    }
    persist(env, &key, &new);
    Ok(())
}

pub(crate) fn balance(env: &Env, project: u64, account: &BytesN<32>) -> LedgerBalance {
    env.storage()
        .persistent()
        .get(&LedgerKey::Account(project, account.clone()))
        .unwrap_or_default()
}

pub(crate) fn totals(env: &Env, project: u64) -> LedgerTotals {
    env.storage()
        .persistent()
        .get(&LedgerKey::Totals(project))
        .unwrap_or_default()
}

pub(crate) fn payout(
    env: &Env,
    project: u64,
    reference: &BytesN<32>,
) -> Result<LedgerPayout, ContractError> {
    match env
        .storage()
        .persistent()
        .get(&LedgerKey::Operation(project, reference.clone()))
    {
        Some(Operation::Payout(payout)) => Ok(payout),
        _ => Err(ContractError::AllowanceNotFound),
    }
}

fn require_signer(caller: &Address, expected: &Address) -> Result<(), ContractError> {
    if caller != expected {
        return Err(ContractError::Unauthorized);
    }
    caller.require_auth();
    Ok(())
}

fn matches_existing(
    env: &Env,
    key: &LedgerKey,
    expected: &Operation,
) -> Result<bool, ContractError> {
    match env.storage().persistent().get::<_, Operation>(key) {
        None => Ok(false),
        Some(previous) if &previous == expected => Ok(true),
        Some(_) => Err(ContractError::InvalidInput),
    }
}

fn record_entry(
    env: &Env,
    project: u64,
    asset: BytesN<32>,
    reference: BytesN<32>,
    kind: &str,
    entry: LedgerEntry,
) {
    env.events().publish(
        (Symbol::new(env, kind), VERSION, project),
        (asset, reference, entry),
    );
}

pub(crate) fn post(
    env: &Env,
    caller: &Address,
    project: u64,
    reference: BytesN<32>,
    entry: LedgerEntry,
) -> Result<(), ContractError> {
    check_paused(env)?;
    let policy = active_policy(env, project)?;
    require_signer(caller, &policy.allocator)?;
    require_amount(entry.amount)?;

    let key = LedgerKey::Operation(project, reference.clone());
    let operation = if matches!(entry.debit, BalanceSource::Account(_)) {
        Operation::Claim(entry.clone())
    } else {
        Operation::Allocation(entry.clone())
    };
    if matches_existing(env, &key, &operation)? {
        return Ok(());
    }

    let mut receiver = balance(env, project, &entry.credit);
    receiver.available = add(receiver.available, entry.amount)?;
    let event = if let BalanceSource::Account(sender) = &entry.debit {
        if sender == &entry.credit {
            return Err(ContractError::InvalidInput);
        }
        let mut source = balance(env, project, sender);
        source.available = subtract(source.available, entry.amount)?;
        persist(env, &LedgerKey::Account(project, sender.clone()), &source);
        "allowance_claimed"
    } else {
        let mut totals = totals(env, project);
        totals.available = add(totals.available, entry.amount)?;
        require_backing(env, &policy.custody, &totals)?;
        persist(env, &LedgerKey::Totals(project), &totals);
        "allowance_allocated"
    };
    persist(
        env,
        &LedgerKey::Account(project, entry.credit.clone()),
        &receiver,
    );
    persist(env, &key, &operation);
    record_entry(env, project, policy.asset, reference, event, entry);
    Ok(())
}

fn write_payout(
    env: &Env,
    project: u64,
    asset: BytesN<32>,
    reference: BytesN<32>,
    event: &str,
    payout: LedgerPayout,
    partial_spent: Option<u128>,
) {
    persist(
        env,
        &LedgerKey::Operation(project, reference.clone()),
        &Operation::Payout(payout.clone()),
    );
    let topics = (Symbol::new(env, event), VERSION, project);
    if let Some(spent) = partial_spent {
        persist(env, &LedgerKey::PayoutSpent(project, reference.clone()), &spent);
        env.events().publish(topics, (asset, reference, (payout, spent)));
    } else {
        env.events().publish(topics, (asset, reference, payout));
    }
}

pub(crate) fn reserve(
    env: &Env,
    caller: &Address,
    project: u64,
    reference: BytesN<32>,
    instruction: PayoutInstruction,
) -> Result<(), ContractError> {
    check_paused(env)?;
    let policy = active_policy(env, project)?;
    require_signer(caller, &policy.allocator)?;
    reserve_authorized(env, project, reference, instruction, &policy)
}

fn reserve_authorized(
    env: &Env,
    project: u64,
    reference: BytesN<32>,
    instruction: PayoutInstruction,
    policy: &LedgerPolicy,
) -> Result<(), ContractError> {
    require_amount(instruction.amount)?;
    let gross = add(instruction.amount, instruction.fee_limit)?;
    require_amount(gross)?;
    if let Some(recipient) = &instruction.native_recipient {
        let Custody::Native(custody) = &policy.custody else {
            return Err(ContractError::InvalidInput);
        };
        if recipient == &custody.wallet || instruction.fee_limit != 0 {
            return Err(ContractError::InvalidInput);
        }
    }
    let key = LedgerKey::Operation(project, reference.clone());
    if let Some(operation) = env.storage().persistent().get::<_, Operation>(&key) {
        return match operation {
            Operation::Payout(existing) if existing.instruction == instruction => Ok(()),
            _ => Err(ContractError::InvalidInput),
        };
    }
    let mut totals = totals(env, project);
    if let BalanceSource::Account(account) = &instruction.account {
        let mut balance = balance(env, project, account);
        balance.available = subtract(balance.available, gross)?;
        balance.reserved = add(balance.reserved, gross)?;
        totals.available = subtract(totals.available, gross)?;
        totals.allowance_reserved = add(totals.allowance_reserved, gross)?;
        persist(env, &LedgerKey::Account(project, account.clone()), &balance);
    } else {
        totals.project_reserved = add(totals.project_reserved, gross)?;
        require_backing(env, &policy.custody, &totals)?;
    }
    persist(env, &LedgerKey::Totals(project), &totals);
    write_payout(
        env,
        project,
        policy.asset.clone(),
        reference,
        "payout_reserved",
        LedgerPayout {
            instruction,
            state: PayoutState::Reserved,
            fee: 0,
            evidence: PayoutEvidence::Pending,
        },
        None,
    );
    Ok(())
}

pub(crate) enum Disposition {
    External(u128),
    PartialExternal { spent: u128, fee: u128 },
    Native,
    Release(u128),
}

pub(crate) fn conclude(
    env: &Env,
    caller: &Address,
    project: u64,
    reference: BytesN<32>,
    evidence: BytesN<32>,
    disposition: Disposition,
) -> Result<(), ContractError> {
    let policy = active_policy(env, project)?;
    require_signer(caller, &policy.settler)?;
    conclude_authorized(env, project, reference, evidence, disposition, &policy)
}

fn conclude_authorized(
    env: &Env,
    project: u64,
    reference: BytesN<32>,
    evidence: BytesN<32>,
    disposition: Disposition,
    policy: &LedgerPolicy,
) -> Result<(), ContractError> {
    let mut payout = payout(env, project, &reference)?;
    let instruction = &payout.instruction;
    let (state, fee, spent, partial_spent) = match disposition {
        Disposition::External(fee) => (PayoutState::Settled, fee, instruction.amount, None),
        Disposition::PartialExternal { spent, fee } if 0 < spent && spent < instruction.amount => {
            (PayoutState::Settled, fee, spent, Some(spent))
        }
        Disposition::PartialExternal { .. } => return Err(ContractError::InvalidInput),
        Disposition::Native => (PayoutState::Settled, 0, instruction.amount, None),
        Disposition::Release(fee) => (PayoutState::Released, fee, 0, None),
    };
    let settle = state == PayoutState::Settled;
    let native = matches!(disposition, Disposition::Native);
    if fee > instruction.fee_limit
        || (settle && instruction.native_recipient.is_some() != native)
        || (!settle && fee != 0 && matches!(&policy.custody, Custody::Native(_)))
    {
        return Err(ContractError::InvalidInput);
    }
    if payout.state != PayoutState::Reserved {
        let recorded_spent: Option<u128> = env.storage().persistent().get(
            &LedgerKey::PayoutSpent(project, reference.clone()),
        );
        return if payout.state == state
            && payout.fee == fee
            && payout.evidence == PayoutEvidence::Verified(evidence)
            && recorded_spent == partial_spent
        {
            Ok(())
        } else {
            Err(ContractError::InvalidInput)
        };
    }

    let gross = add(instruction.amount, instruction.fee_limit)?;
    let unused = gross - spent - fee;
    let mut totals = totals(env, project);
    if let BalanceSource::Account(account) = &instruction.account {
        let mut balance = balance(env, project, account);
        balance.reserved = subtract(balance.reserved, gross)?;
        balance.available = add(balance.available, unused)?;
        totals.allowance_reserved = subtract(totals.allowance_reserved, gross)?;
        totals.available = add(totals.available, unused)?;
        persist(env, &LedgerKey::Account(project, account.clone()), &balance);
    } else {
        totals.project_reserved = subtract(totals.project_reserved, gross)?;
    }
    if partial_spent.is_some() {
        require_backing(env, &policy.custody, &totals)?;
    }
    persist(env, &LedgerKey::Totals(project), &totals);

    if native {
        check_paused(env)?;
        let Custody::Native(custody) = &policy.custody else {
            return Err(ContractError::InvalidInput);
        };
        let recipient = instruction
            .native_recipient
            .as_ref()
            .ok_or(ContractError::InvalidInput)?;
        custody.wallet.require_auth();
        token::Client::new(env, &custody.token).transfer(
            &custody.wallet,
            recipient,
            &(instruction.amount as i128),
        );
    }
    payout.state = state;
    payout.fee = fee;
    payout.evidence = PayoutEvidence::Verified(evidence);
    let event = if partial_spent.is_some() {
        "payout_partially_settled"
    } else if settle {
        "payout_settled"
    } else {
        "payout_released"
    };
    write_payout(env, project, policy.asset.clone(), reference, event, payout, partial_spent);
    Ok(())
}

pub(crate) fn withdraw_native(
    env: &Env,
    caller: &Address,
    project: u64,
    reference: BytesN<32>,
    instruction: PayoutInstruction,
) -> Result<(), ContractError> {
    check_paused(env)?;
    let policy = active_policy(env, project)?;
    require_signer(caller, &policy.settler)?;
    if !matches!(instruction.account, BalanceSource::Account(_)) || instruction.native_recipient.is_none() {
        return Err(ContractError::InvalidInput);
    }
    require_backing(env, &policy.custody, &totals(env, project))?;
    reserve_authorized(env, project, reference.clone(), instruction, &policy)?;
    conclude_authorized(env, project, reference.clone(), reference, Disposition::Native, &policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProjectContract, ProjectContractClient};
    use soroban_sdk::{testutils::Address as _, String};

    fn id(env: &Env, value: u8) -> BytesN<32> {
        BytesN::from_array(env, &[value; 32])
    }

    #[test]
    fn claims_and_payouts_preserve_totals_across_replays() {
        let env = Env::default();
        env.mock_all_auths();
        let client = ProjectContractClient::new(&env, &env.register(ProjectContract, ()));
        let owner = Address::generate(&env);
        let allocator = Address::generate(&env);
        let settler = Address::generate(&env);
        let recipient = id(&env, 1);
        let vendor = id(&env, 2);
        client.initialize(&owner);
        client.register_payment_ledger(
            &owner,
            &9,
            &LedgerPolicy {
                asset: id(&env, 10),
                allocator: allocator.clone(),
                settler: settler.clone(),
                custody: Custody::External,
            },
        );
        let grant = LedgerEntry {
            credit: recipient.clone(),
            debit: BalanceSource::Project,
            amount: 1_000,
        };
        client.post_ledger_entry(&allocator, &9, &id(&env, 3), &grant);
        client.post_ledger_entry(&allocator, &9, &id(&env, 3), &grant);
        assert!(client
            .try_post_ledger_entry(&settler, &9, &id(&env, 3), &grant)
            .is_err());
        assert!(client
            .try_allocate_cash_allowance(
                &owner,
                &9,
                &owner,
                &100,
                &String::from_str(&env, "NGN"),
                &None
            )
            .is_err());

        client.post_ledger_entry(
            &allocator,
            &9,
            &id(&env, 4),
            &LedgerEntry {
                credit: vendor.clone(),
                debit: BalanceSource::Account(recipient.clone()),
                amount: 300,
            },
        );
        let payout = PayoutInstruction {
            account: BalanceSource::Account(vendor.clone()),
            amount: 250,
            fee_limit: 20,
            destination: id(&env, 12),
            native_recipient: None,
        };
        client.reserve_ledger_payout(&allocator, &9, &id(&env, 5), &payout);
        client.reserve_ledger_payout(&allocator, &9, &id(&env, 5), &payout);
        assert_eq!(
            client.get_ledger_totals(&9),
            LedgerTotals {
                available: 730,
                allowance_reserved: 270,
                project_reserved: 0,
            }
        );
        assert!(client
            .try_settle_ledger_payout(&settler, &9, &id(&env, 5), &21, &id(&env, 13))
            .is_err());
        client.settle_ledger_payout(&settler, &9, &id(&env, 5), &8, &id(&env, 13));
        client.settle_ledger_payout(&settler, &9, &id(&env, 5), &8, &id(&env, 13));
        assert!(client
            .try_release_ledger_payout(&settler, &9, &id(&env, 5), &id(&env, 14))
            .is_err());
        assert_eq!(
            client.get_ledger_balance(&9, &vendor),
            LedgerBalance {
                available: 42,
                reserved: 0
            }
        );

        client.reserve_ledger_payout(
            &allocator,
            &9,
            &id(&env, 6),
            &PayoutInstruction {
                account: BalanceSource::Account(recipient.clone()),
                ..payout.clone()
            },
        );
        client.release_ledger_payout(&settler, &9, &id(&env, 6), &id(&env, 14));
        assert_eq!(
            client.get_ledger_balance(&9, &recipient),
            LedgerBalance {
                available: 700,
                reserved: 0
            }
        );
        client.reserve_ledger_payout(
            &allocator,
            &9,
            &id(&env, 7),
            &PayoutInstruction {
                account: BalanceSource::Project,
                ..payout
            },
        );
        assert_eq!(client.get_ledger_totals(&9).project_reserved, 270);
        client.release_ledger_payout(&settler, &9, &id(&env, 7), &id(&env, 15));
        assert_eq!(
            client.get_ledger_totals(&9),
            LedgerTotals {
                available: 742,
                ..LedgerTotals::default()
            }
        );
    }

    #[test]
    fn failed_external_payment_returns_principal_and_debits_only_verified_fee() {
        let env = Env::default();
        env.mock_all_auths();
        let client = ProjectContractClient::new(&env, &env.register(ProjectContract, ()));
        let owner = Address::generate(&env);
        let allocator = Address::generate(&env);
        let settler = Address::generate(&env);
        let account = id(&env, 1);
        let reference = id(&env, 3);
        let proof = id(&env, 4);
        client.initialize(&owner);
        client.register_payment_ledger(
            &owner,
            &9,
            &LedgerPolicy {
                asset: id(&env, 10),
                allocator: allocator.clone(),
                settler: settler.clone(),
                custody: Custody::External,
            },
        );
        client.post_ledger_entry(
            &allocator,
            &9,
            &id(&env, 2),
            &LedgerEntry {
                credit: account.clone(),
                debit: BalanceSource::Project,
                amount: 100,
            },
        );
        let instruction = PayoutInstruction {
            account: BalanceSource::Account(account.clone()),
            amount: 90,
            fee_limit: 10,
            destination: id(&env, 11),
            native_recipient: None,
        };
        client.reserve_ledger_payout(&allocator, &9, &reference, &instruction);
        assert!(client.try_release_ledger_payout_with_fee(&allocator, &9, &reference, &3, &proof).is_err());
        assert!(client.try_release_ledger_payout_with_fee(&settler, &9, &reference, &11, &proof).is_err());
        assert_eq!(client.get_ledger_balance(&9, &account).reserved, 100);

        client.release_ledger_payout_with_fee(&settler, &9, &reference, &3, &proof);
        client.release_ledger_payout_with_fee(&settler, &9, &reference, &3, &proof);
        assert!(client.try_release_ledger_payout(&settler, &9, &reference, &proof).is_err());
        assert!(client.try_release_ledger_payout_with_fee(&settler, &9, &reference, &4, &proof).is_err());
        assert!(client.try_settle_ledger_payout(&settler, &9, &reference, &3, &proof).is_err());
        assert_eq!(
            client.get_ledger_payout(&9, &reference),
            LedgerPayout { instruction, state: PayoutState::Released, fee: 3, evidence: PayoutEvidence::Verified(proof) },
        );
        assert_eq!(client.get_ledger_balance(&9, &account), LedgerBalance { available: 97, reserved: 0 });
        assert_eq!(client.get_ledger_totals(&9), LedgerTotals { available: 97, ..LedgerTotals::default() });
    }

    #[test]
    fn partial_settlement_restores_only_backed_funds_to_the_original_allowance() {
        let env = Env::default();
        env.mock_all_auths();
        let contract = env.register(ProjectContract, ());
        let client = ProjectContractClient::new(&env, &contract);
        let owner = Address::generate(&env);
        let allocator = Address::generate(&env);
        let settler = Address::generate(&env);
        let wallet = Address::generate(&env);
        let asset = env.register_stellar_asset_contract_v2(owner.clone()).address();
        let issuer = token::StellarAssetClient::new(&env, &asset);
        let reference = id(&env, 4);
        let evidence = id(&env, 5);
        let account = id(&env, 1);
        client.initialize(&owner);
        client.register_payment_ledger(&owner, &9, &LedgerPolicy {
            asset: id(&env, 6),
            allocator: allocator.clone(),
            settler: settler.clone(),
            custody: Custody::Native(NativeCustody { token: asset.clone(), wallet: wallet.clone() }),
        });
        issuer.mint(&wallet, &120);
        client.post_ledger_entry(&allocator, &9, &id(&env, 2), &LedgerEntry {
            credit: account.clone(), debit: BalanceSource::Project, amount: 120,
        });
        let instruction = PayoutInstruction {
            account: BalanceSource::Account(account.clone()),
            amount: 100,
            fee_limit: 10,
            destination: id(&env, 3),
            native_recipient: None,
        };
        client.reserve_ledger_payout(&allocator, &9, &reference, &instruction);
        token::Client::new(&env, &asset).burn(&wallet, &105);
        assert!(client.try_settle_ledger_payout_partial(&allocator, &9, &reference, &80, &5, &evidence).is_err());
        for (spent, fee) in [(0, 5), (100, 5), (101, 5), (80, 11), (80, 5)] {
            assert!(client.try_settle_ledger_payout_partial(&settler, &9, &reference, &spent, &fee, &evidence).is_err());
        }
        assert_eq!(client.get_ledger_balance(&9, &account), LedgerBalance { available: 10, reserved: 110 });
        assert_eq!(client.get_ledger_payout(&9, &reference).state, PayoutState::Reserved);

        issuer.mint(&wallet, &20);
        client.pause_contract(&owner);
        client.settle_ledger_payout_partial(&settler, &9, &reference, &80, &5, &evidence);
        client.settle_ledger_payout_partial(&settler, &9, &reference, &80, &5, &evidence);
        assert!(client.try_settle_ledger_payout_partial(&settler, &9, &reference, &81, &5, &evidence).is_err());
        assert!(client.try_settle_ledger_payout_partial(&settler, &9, &reference, &80, &5, &id(&env, 7)).is_err());
        assert!(client.try_settle_ledger_payout(&settler, &9, &reference, &5, &evidence).is_err());
        assert!(client.try_release_ledger_payout(&settler, &9, &reference, &evidence).is_err());
        assert_eq!(client.get_ledger_payout(&9, &reference), LedgerPayout {
            instruction, state: PayoutState::Settled, fee: 5, evidence: PayoutEvidence::Verified(evidence),
        });
        assert_eq!(client.get_ledger_balance(&9, &account), LedgerBalance { available: 35, reserved: 0 });
        assert_eq!(client.get_ledger_totals(&9), LedgerTotals { available: 35, ..LedgerTotals::default() });
        env.as_contract(&contract, || {
            assert_eq!(env.storage().persistent().get(&LedgerKey::PayoutSpent(9, reference)), Some(80u128));
        });
    }

    #[test]
    fn native_transfer_and_debit_are_atomic() {
        let env = Env::default();
        env.mock_all_auths();
        let client = ProjectContractClient::new(&env, &env.register(ProjectContract, ()));
        let owner = Address::generate(&env);
        let allocator = Address::generate(&env);
        let settler = Address::generate(&env);
        let custody = Address::generate(&env);
        let recipient = Address::generate(&env);
        let stellar_asset = env.register_stellar_asset_contract_v2(owner.clone());
        stellar_asset.issuer().set_flag(soroban_sdk::testutils::IssuerFlags::RevocableFlag);
        let asset = stellar_asset.address();
        let token = token::Client::new(&env, &asset);
        let issuer = token::StellarAssetClient::new(&env, &asset);
        client.initialize(&owner);
        client.register_payment_ledger(
            &owner,
            &9,
            &LedgerPolicy {
                asset: id(&env, 10),
                allocator: allocator.clone(),
                settler: settler.clone(),
                custody: Custody::Native(NativeCustody {
                    token: asset.clone(),
                    wallet: custody.clone(),
                }),
            },
        );
        let grant = LedgerEntry {
            credit: id(&env, 2),
            debit: BalanceSource::Project,
            amount: 100,
        };
        assert!(client
            .try_post_ledger_entry(&allocator, &9, &id(&env, 1), &grant)
            .is_err());
        assert_eq!(client.get_ledger_totals(&9), LedgerTotals::default());
        issuer.mint(&custody, &100);
        client.post_ledger_entry(&allocator, &9, &id(&env, 1), &grant);
        assert!(client
            .try_reserve_ledger_payout(
                &allocator,
                &9,
                &id(&env, 4),
                &PayoutInstruction {
                    account: BalanceSource::Project,
                    amount: 1,
                    fee_limit: 0,
                    destination: id(&env, 11),
                    native_recipient: Some(recipient.clone()),
                },
            )
            .is_err());
        assert_eq!(client.get_ledger_totals(&9).project_reserved, 0);
        client.reserve_ledger_payout(
            &allocator,
            &9,
            &id(&env, 3),
            &PayoutInstruction {
                account: BalanceSource::Account(id(&env, 2)),
                amount: 100,
                fee_limit: 0,
                destination: id(&env, 11),
                native_recipient: Some(recipient.clone()),
            },
        );
        assert!(client
            .try_settle_ledger_payout(&settler, &9, &id(&env, 3), &0, &id(&env, 12))
            .is_err());
        token.burn(&custody, &100);
        assert!(client
            .try_pay_ledger_payout(&settler, &9, &id(&env, 3))
            .is_err());
        assert_eq!(
            client.get_ledger_payout(&9, &id(&env, 3)).state,
            PayoutState::Reserved
        );
        issuer.mint(&custody, &100);
        client.pay_ledger_payout(&settler, &9, &id(&env, 3));
        client.pay_ledger_payout(&settler, &9, &id(&env, 3));
        assert_eq!(token.balance(&recipient), 100);
        assert_eq!(client.get_ledger_totals(&9), LedgerTotals::default());

        issuer.mint(&custody, &100);
        client.post_ledger_entry(&allocator, &9, &id(&env, 5), &grant);
        let direct = PayoutInstruction {
            account: BalanceSource::Account(id(&env, 2)),
            amount: 100,
            fee_limit: 0,
            destination: id(&env, 11),
            native_recipient: Some(recipient.clone()),
        };
        let reference = id(&env, 6);
        assert!(client.try_withdraw_ledger_native(&allocator, &9, &reference, &direct).is_err());
        token.burn(&custody, &1);
        assert!(client.try_withdraw_ledger_native(&settler, &9, &reference, &direct).is_err());
        assert!(client.try_get_ledger_payout(&9, &reference).is_err());
        let balance = client.get_ledger_balance(&9, &id(&env, 2));
        assert_eq!((balance.available, balance.reserved), (100, 0));
        issuer.mint(&custody, &1);
        issuer.set_authorized(&recipient, &false);
        assert!(client.try_withdraw_ledger_native(&settler, &9, &reference, &direct).is_err());
        assert!(client.try_get_ledger_payout(&9, &reference).is_err());
        let balance = client.get_ledger_balance(&9, &id(&env, 2));
        assert_eq!((balance.available, balance.reserved), (100, 0));
        issuer.set_authorized(&recipient, &true);
        client.withdraw_ledger_native(&settler, &9, &reference, &direct);
        client.withdraw_ledger_native(&settler, &9, &reference, &direct);
        assert!(client.try_withdraw_ledger_native(&settler, &9, &reference, &PayoutInstruction {
            amount: 99, ..direct
        }).is_err());
        assert_eq!(client.get_ledger_payout(&9, &reference).state, PayoutState::Settled);
        assert_eq!(token.balance(&custody), 0);
        assert_eq!(token.balance(&recipient), 200);
        assert_eq!(client.get_ledger_totals(&9), LedgerTotals::default());
    }
}
