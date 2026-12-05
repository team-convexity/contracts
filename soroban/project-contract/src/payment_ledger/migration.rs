use soroban_sdk::{contracttype, token, Address, Bytes, BytesN, Env, String, Symbol, Vec};

use super::{
    add, policy, record_entry, register_policy, require_amount, require_backing, require_signer,
    totals, BalanceSource, Custody, LedgerBalance, LedgerEntry, LedgerKey, LedgerPolicy, NativeCustody, Operation, VERSION,
};
use crate::{
    funded_cash::persist, read_cash_withdrawal_funding, require_owner, ContractError, CASH_CUSTODY_SCOPE_KEY, MAX_BATCH_LEN,
};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerMigrationPlan {
    pub source_digest: BytesN<32>,
    pub root: BytesN<32>,
    pub accounts: u32,
    pub amount: u128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LedgerMigrationTerms {
    Unplanned,
    Planned(LedgerMigrationPlan),
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerMigration {
    pub plan: LedgerMigrationTerms,
    pub remaining: BytesN<32>,
    pub imported_accounts: u32,
    pub imported_amount: u128,
    pub complete: bool,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerMigrationEntry {
    pub account: BytesN<32>,
    pub amount: u128,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerMigrationCustody {
    pub currency: String,
    pub source: Address,
    pub moved: Option<u128>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerMigrationCustodyReceipt {
    pub source: Address,
    pub destination: Address,
    pub token: Address,
    pub amount: u128,
    pub source_digest: BytesN<32>,
}

#[contracttype]
#[derive(Clone, Eq, PartialEq)]
struct MigrationBatch {
    accounts: u32,
    commitment: BytesN<32>,
}

fn empty(env: &Env) -> BytesN<32> {
    BytesN::from_array(env, &[0; 32])
}

// The source manifest is committed from the last row to the first. Each batch
// proves the exact next prefix without loading the remaining accounts on chain.
fn entry_commitment(
    env: &Env,
    project: u64,
    index: u32,
    entry: &LedgerMigrationEntry,
    next: &BytesN<32>,
) -> BytesN<32> {
    let mut bytes = Bytes::from_slice(env, b"CHATS:ledger-migration-entry:v1\0");
    bytes.extend_from_array(&project.to_be_bytes());
    bytes.extend_from_array(&index.to_be_bytes());
    bytes.append(&Bytes::from(&entry.account));
    bytes.extend_from_array(&entry.amount.to_be_bytes());
    bytes.append(&Bytes::from(next));
    env.crypto().sha256(&bytes).into()
}

fn find(env: &Env, project: u64) -> Option<LedgerMigration> {
    env.storage()
        .persistent()
        .get(&LedgerKey::Migration(project))
}

pub(crate) fn read(env: &Env, project: u64) -> Result<LedgerMigration, ContractError> {
    find(env, project).ok_or(ContractError::InvalidProjectId)
}

pub(crate) fn read_custody(env: &Env, project: u64) -> Option<LedgerMigrationCustody> {
    env.storage().persistent().get(&LedgerKey::MigrationCustody(project))
}

fn persist_progress(env: &Env, project: u64, state: &LedgerMigration) {
    persist(env, &LedgerKey::Migration(project), state);
    let storage = env.storage().persistent();
    for key in [LedgerKey::MigrationCustody(project), LedgerKey::MigrationPoolFloor(project)] {
        if !storage.has(&key) {
            continue;
        }
        let lifetime = env.storage().max_ttl();
        storage.extend_ttl(&key, lifetime / 2, lifetime);
    }
}

fn pool_floor(env: &Env, project: u64) -> Option<u128> {
    env.storage().persistent().get(&LedgerKey::MigrationPoolFloor(project))
}

pub(super) fn require_complete(env: &Env, project: u64) -> Result<(), ContractError> {
    if find(env, project).is_some_and(|state| !state.complete) {
        return Err(ContractError::InvalidInput);
    }
    Ok(())
}

pub(crate) fn begin(
    env: &Env,
    owner: &Address,
    project: u64,
    new: LedgerPolicy,
) -> Result<(), ContractError> {
    begin_with_source(env, owner, project, new, None, None)
}

pub(crate) fn begin_custody_migration(
    env: &Env,
    owner: &Address,
    project: u64,
    new: LedgerPolicy,
    currency: String,
    source: Address,
) -> Result<(), ContractError> {
    let Custody::Native(destination) = &new.custody else {
        return Err(ContractError::InvalidInput);
    };
    let legacy = read_cash_withdrawal_funding(env, project, &currency)?;
    if source != legacy.custody || destination.token != legacy.asset || source == destination.wallet
        || &source == owner || source == new.allocator || source == new.settler
    {
        return Err(ContractError::InvalidInput);
    }
    begin_with_source(env, owner, project, new, Some(LedgerMigrationCustody {
        currency, source, moved: None,
    }), None)
}

pub(crate) fn begin_pool_migration(
    env: &Env, owner: &Address, project: u64, new: LedgerPolicy, currency: String,
    source: Address, minimum_remaining: u128,
) -> Result<(), ContractError> {
    let Custody::Native(destination) = &new.custody else {
        return Err(ContractError::InvalidInput);
    };
    let dedicated = (Symbol::new(env, CASH_CUSTODY_SCOPE_KEY), destination.token.clone(), source.clone());
    if (currency != String::from_str(env, "USDC") && currency != String::from_str(env, "ChatsUSDC"))
        || source == destination.wallet || &source == owner || source == new.allocator || source == new.settler
        || source == destination.token || source == env.current_contract_address()
        || super::native_custody_is_bound(env, &destination.token, &source)
        || env.storage().persistent().has(&dedicated)
        || read_cash_withdrawal_funding(env, project, &currency).is_ok()
        || minimum_remaining > i128::MAX as u128
    {
        return Err(ContractError::InvalidInput);
    }
    source.require_auth();
    begin_with_source(env, owner, project, new, Some(LedgerMigrationCustody {
        currency, source, moved: None,
    }), Some(minimum_remaining))
}

fn begin_with_source(
    env: &Env,
    owner: &Address,
    project: u64,
    new: LedgerPolicy,
    source: Option<LedgerMigrationCustody>,
    floor: Option<u128>,
) -> Result<(), ContractError> {
    require_owner(env, owner)?;
    if owner == &new.allocator || owner == &new.settler {
        return Err(ContractError::Unauthorized);
    }
    if let Custody::Native(custody) = &new.custody {
        if owner == &custody.wallet
            || new.allocator == custody.wallet
            || new.settler == custody.wallet
        {
            return Err(ContractError::Unauthorized);
        }
    }
    new.allocator.require_auth();
    if find(env, project).is_some() {
        let existing = read_custody(env, project);
        let matches_source = match (&existing, &source) {
            (Some(existing), Some(source)) => existing.source == source.source && existing.currency == source.currency,
            (None, None) => true,
            _ => false,
        };
        return if policy(env, project)? == new && matches_source && pool_floor(env, project) == floor {
            Ok(())
        } else {
            Err(ContractError::InvalidInput)
        };
    }

    let storage = env.storage().persistent();
    if storage.has(&LedgerKey::Policy(project)) || storage.has(&LedgerKey::Totals(project)) {
        return Err(ContractError::InvalidInput);
    }
    // Retire the legacy methods before taking the final source snapshot.
    register_policy(env, project, new.clone())?;
    let state = LedgerMigration {
        remaining: empty(env),
        plan: LedgerMigrationTerms::Unplanned,
        imported_accounts: 0,
        imported_amount: 0,
        complete: false,
    };
    if let Some(source) = source {
        persist(env, &LedgerKey::MigrationCustody(project), &source);
    }
    if let Some(floor) = floor {
        persist(env, &LedgerKey::MigrationPoolFloor(project), &floor);
    }
    persist_progress(env, project, &state);
    env.events().publish(
        (
            Symbol::new(env, "ledger_migration_started"),
            VERSION,
            project,
        ),
        new.asset,
    );
    Ok(())
}

pub(crate) fn plan(
    env: &Env,
    owner: &Address,
    project: u64,
    plan: LedgerMigrationPlan,
) -> Result<(), ContractError> {
    require_owner(env, owner)?;
    let mut state = read(env, project)?;
    policy(env, project)?.allocator.require_auth();
    if let LedgerMigrationTerms::Planned(existing) = &state.plan {
        return if existing == &plan {
            Ok(())
        } else {
            Err(ContractError::InvalidInput)
        };
    }

    let zero = empty(env);
    if plan.source_digest == zero
        || (plan.accounts == 0) != (plan.root == zero)
        || (plan.accounts == 0) != (plan.amount == 0)
    {
        return Err(ContractError::InvalidInput);
    }
    if plan.accounts > 0 {
        require_amount(plan.amount)?;
        if plan.amount < u128::from(plan.accounts) {
            return Err(ContractError::InvalidInput);
        }
    }
    state.remaining = plan.root.clone();
    state.plan = LedgerMigrationTerms::Planned(plan.clone());
    persist_progress(env, project, &state);
    env.events().publish(
        (
            Symbol::new(env, "ledger_migration_planned"),
            VERSION,
            project,
        ),
        plan,
    );
    Ok(())
}

pub(crate) fn append(
    env: &Env,
    allocator: &Address,
    project: u64,
    start: u32,
    entries: Vec<LedgerMigrationEntry>,
    next: BytesN<32>,
) -> Result<(), ContractError> {
    let mut state = read(env, project)?;
    let bound = policy(env, project)?;
    require_signer(allocator, &bound.allocator)?;
    let LedgerMigrationTerms::Planned(plan) = &state.plan else {
        return Err(ContractError::InvalidInput);
    };
    let end = start
        .checked_add(entries.len())
        .ok_or(ContractError::InvalidInput)?;
    if entries.is_empty()
        || entries.len() > MAX_BATCH_LEN
        || end > plan.accounts
        || (end == plan.accounts) != (next == empty(env))
    {
        return Err(ContractError::InvalidInput);
    }
    let mut commitment = next.clone();
    let mut amount = 0;
    for (offset, entry) in entries.iter().enumerate().rev() {
        require_amount(entry.amount)?;
        amount = add(amount, entry.amount)?;
        commitment = entry_commitment(env, project, start + offset as u32, &entry, &commitment);
    }
    let batch = MigrationBatch {
        accounts: entries.len(),
        commitment,
    };
    let key = LedgerKey::MigrationBatch(project, start);
    let storage = env.storage().persistent();
    if let Some(previous) = storage.get::<_, MigrationBatch>(&key) {
        return if previous == batch {
            Ok(())
        } else {
            Err(ContractError::InvalidInput)
        };
    }
    if state.complete || start != state.imported_accounts || batch.commitment != state.remaining {
        return Err(ContractError::InvalidInput);
    }
    let imported_amount = add(state.imported_amount, amount)?;
    let remaining_amount = plan
        .amount
        .checked_sub(imported_amount)
        .ok_or(ContractError::InvalidInput)?;
    let remaining_accounts = plan.accounts - end;
    if remaining_amount < u128::from(remaining_accounts)
        || (remaining_accounts == 0 && remaining_amount != 0)
    {
        return Err(ContractError::InvalidInput);
    }

    for (offset, entry) in entries.iter().enumerate() {
        let account_key = LedgerKey::Account(project, entry.account.clone());
        if storage.has(&account_key) {
            return Err(ContractError::InvalidInput);
        }
        persist(
            env,
            &account_key,
            &LedgerBalance {
                available: entry.amount,
                reserved: 0,
            },
        );
        let reference = entry_commitment(env, project, start + offset as u32, &entry, &plan.root);
        let credit = LedgerEntry {
            credit: entry.account,
            debit: BalanceSource::Project,
            amount: entry.amount,
        };
        persist(
            env,
            &LedgerKey::Operation(project, reference.clone()),
            &Operation::Allocation(credit.clone()),
        );
        record_entry(
            env,
            project,
            bound.asset.clone(),
            reference,
            "allowance_allocated",
            credit,
        );
    }
    let mut project_totals = totals(env, project);
    if project_totals.available != state.imported_amount
        || project_totals.allowance_reserved != 0
        || project_totals.project_reserved != 0
    {
        return Err(ContractError::InvalidInput);
    }
    project_totals.available = imported_amount;
    persist(env, &LedgerKey::Totals(project), &project_totals);
    state.remaining = next;
    state.imported_accounts = end;
    state.imported_amount = imported_amount;
    persist_progress(env, project, &state);
    persist(env, &key, &batch);
    env.events().publish(
        (
            Symbol::new(env, "ledger_migration_appended"),
            VERSION,
            project,
        ),
        (start, end, state.remaining, amount),
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum CustodyTransfer {
    None,
    Dedicated(u128),
    Shared,
}

pub(crate) fn finish(env: &Env, owner: &Address, project: u64) -> Result<(), ContractError> {
    finish_with_custody(env, owner, project, CustodyTransfer::None)
}

pub(crate) fn finish_custody_migration(
    env: &Env, owner: &Address, project: u64, source_units: u128,
) -> Result<(), ContractError> {
    finish_with_custody(env, owner, project, CustodyTransfer::Dedicated(source_units))
}

pub(crate) fn finish_pool_migration(env: &Env, owner: &Address, project: u64) -> Result<(), ContractError> {
    finish_with_custody(env, owner, project, CustodyTransfer::Shared)
}

fn finish_with_custody(
    env: &Env, owner: &Address, project: u64, transfer: CustodyTransfer,
) -> Result<(), ContractError> {
    require_owner(env, owner)?;
    let mut state = read(env, project)?;
    let bound = policy(env, project)?;
    bound.allocator.require_auth();
    let custody = read_custody(env, project);
    let floor = pool_floor(env, project);
    let LedgerMigrationTerms::Planned(plan) = &state.plan else {
        return Err(ContractError::InvalidInput);
    };
    let source_units = match (transfer, floor) {
        (CustodyTransfer::None, None) => None,
        (CustodyTransfer::Dedicated(units), None) => Some(units),
        (CustodyTransfer::Shared, Some(_)) => Some(plan.amount),
        _ => return Err(ContractError::InvalidInput),
    };
    if custody.is_some() != source_units.is_some() {
        return Err(ContractError::InvalidInput);
    }
    if state.complete {
        return if custody.and_then(|source| source.moved) == source_units {
            Ok(())
        } else {
            Err(ContractError::InvalidInput)
        };
    }
    let project_totals = totals(env, project);
    if state.remaining != empty(env)
        || state.imported_accounts != plan.accounts
        || state.imported_amount != plan.amount
        || project_totals.available != plan.amount
        || project_totals.allowance_reserved != 0
        || project_totals.project_reserved != 0
    {
        return Err(ContractError::InvalidInput);
    }
    if let (Some(mut custody), Some(amount)) = (custody, source_units) {
        let Custody::Native(destination) = &bound.custody else {
            return Err(ContractError::InvalidInput);
        };
        if custody.moved.is_some() {
            return Err(ContractError::InvalidInput);
        }
        if floor.is_some() {
            let dedicated = (
                Symbol::new(env, CASH_CUSTODY_SCOPE_KEY), destination.token.clone(), custody.source.clone(),
            );
            if super::native_custody_is_bound(env, &destination.token, &custody.source)
                || env.storage().persistent().has(&dedicated)
            {
                return Err(ContractError::InvalidInput);
            }
        } else {
            let legacy = read_cash_withdrawal_funding(env, project, &custody.currency)?;
            if legacy.custody != custody.source || legacy.asset != destination.token {
                return Err(ContractError::InvalidInput);
            }
        }
        move_custody(env, project, &mut custody, destination, plan, amount, floor)?;
    }
    require_backing(env, &bound.custody, &project_totals)?;
    state.complete = true;
    persist_progress(env, project, &state);
    env.events().publish(
        (
            Symbol::new(env, "ledger_migration_completed"),
            VERSION,
            project,
        ),
        plan.clone(),
    );
    Ok(())
}

fn move_custody(
    env: &Env, project: u64, custody: &mut LedgerMigrationCustody, destination: &NativeCustody,
    plan: &LedgerMigrationPlan, units: u128, floor: Option<u128>,
) -> Result<(), ContractError> {
    let amount = i128::try_from(units).map_err(|_| ContractError::InvalidInput)?;
    let token = token::Client::new(env, &destination.token);
    let before = token.balance(&custody.source);
    let remaining = before.checked_sub(amount).ok_or(ContractError::InsufficientFunds)?;
    let minimum = floor.unwrap_or(0) as i128;
    if units < plan.amount || remaining < minimum || (floor.is_none() && remaining != 0) {
        return Err(ContractError::InsufficientFunds);
    }
    custody.source.require_auth();
    if amount > 0 {
        let previous = token.balance(&destination.wallet);
        token.transfer(&custody.source, &destination.wallet, &amount);
        if token.balance(&custody.source) != remaining
            || token.balance(&destination.wallet).checked_sub(previous) != Some(amount)
        {
            return Err(ContractError::StorageCorruption);
        }
    }
    custody.moved = Some(units);
    persist(env, &LedgerKey::MigrationCustody(project), custody);
    env.events().publish((Symbol::new(env, "ledger_migration_custody_moved"), VERSION, project),
        LedgerMigrationCustodyReceipt {
            source: custody.source.clone(), destination: destination.wallet.clone(), token: destination.token.clone(),
            amount: units, source_digest: plan.source_digest.clone(),
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Custody, NativeCustody, PayoutInstruction, ProjectContract, ProjectContractClient, ROLE_NGO,
    };
    use soroban_sdk::{
        testutils::{Address as _, MockAuth, MockAuthInvoke},
        token, vec, IntoVal, String,
    };

    fn id(env: &Env, value: u8) -> BytesN<32> {
        BytesN::from_array(env, &[value; 32])
    }

    fn setup(env: &Env) -> (ProjectContractClient<'_>, Address, LedgerPolicy) {
        env.mock_all_auths();
        let client = ProjectContractClient::new(env, &env.register(ProjectContract, ()));
        let owner = Address::generate(env);
        client.initialize(&owner);
        (
            client,
            owner,
            LedgerPolicy {
                allocator: Address::generate(env),
                settler: Address::generate(env),
                asset: id(env, 99),
                custody: Custody::External,
            },
        )
    }

    #[test]
    fn freezes_legacy_cash_and_imports_the_committed_prefix_once() {
        let env = Env::default();
        let (client, owner, policy) = setup(&env);
        let project = 42;
        let ngo = Address::generate(&env);
        let recipient = Address::generate(&env);
        let currency = String::from_str(&env, "NGN");
        client.add_role(&owner, &project, &ROLE_NGO, &ngo);
        client.allocate_cash_allowance(&ngo, &project, &recipient, &2975, &currency, &None);
        client.begin_ledger_migration(&owner, &project, &policy);
        assert!(client
            .try_allocate_cash_allowance(&ngo, &project, &recipient, &1, &currency, &None)
            .is_err());
        assert_eq!(
            client
                .get_cash_allowance(&project, &recipient, &currency)
                .amount,
            2975
        );

        let first = LedgerMigrationEntry {
            account: id(&env, 1),
            amount: 2975,
        };
        let second = LedgerMigrationEntry {
            account: id(&env, 2),
            amount: 1 << 66,
        };
        let tail = entry_commitment(&env, project, 1, &second, &empty(&env));
        let root = entry_commitment(&env, project, 0, &first, &tail);
        assert_eq!(
            root.to_array(),
            [
                0xce, 0xa9, 0x31, 0x56, 0x25, 0x07, 0x8e, 0x24, 0x72, 0x0b, 0xb8, 0x83, 0x94, 0x46,
                0x62, 0x84, 0x62, 0xcc, 0x8c, 0x9a, 0x0d, 0x48, 0x2e, 0x51, 0xe6, 0x58, 0x4f, 0x9c,
                0x60, 0x0e, 0x21, 0x71,
            ]
        );
        let first_batch = vec![&env, first.clone()];
        let second_batch = vec![&env, second.clone()];
        assert!(client
            .try_append_ledger_migration(&policy.allocator, &project, &0, &first_batch, &tail)
            .is_err());
        assert!(client
            .try_finish_ledger_migration(&owner, &project)
            .is_err());
        let plan = LedgerMigrationPlan {
            source_digest: id(&env, 3),
            root,
            accounts: 2,
            amount: first.amount + second.amount,
        };
        client.plan_ledger_migration(&owner, &project, &plan);
        client.plan_ledger_migration(&owner, &project, &plan);
        assert!(client
            .try_plan_ledger_migration(
                &owner,
                &project,
                &LedgerMigrationPlan {
                    amount: plan.amount + 1,
                    ..plan.clone()
                }
            )
            .is_err());
        assert!(client
            .try_append_ledger_migration(
                &policy.allocator,
                &project,
                &1,
                &second_batch,
                &empty(&env)
            )
            .is_err());
        assert!(client
            .try_append_ledger_migration(
                &policy.allocator,
                &project,
                &0,
                &first_batch,
                &id(&env, 5)
            )
            .is_err());
        assert_eq!(client.get_ledger_totals(&project).available, 0);

        client.append_ledger_migration(&policy.allocator, &project, &0, &first_batch, &tail);
        client.append_ledger_migration(&policy.allocator, &project, &0, &first_batch, &tail);
        assert_eq!(
            client
                .get_ledger_balance(&project, &first.account)
                .available,
            first.amount
        );
        assert_eq!(client.get_ledger_migration(&project).imported_accounts, 1);
        assert!(client
            .try_finish_ledger_migration(&owner, &project)
            .is_err());
        assert!(client
            .try_register_payment_ledger(&owner, &project, &policy)
            .is_err());
        let payout = PayoutInstruction {
            account: BalanceSource::Account(first.account.clone()),
            amount: 1,
            fee_limit: 0,
            destination: id(&env, 15),
            native_recipient: None,
        };
        assert!(client
            .try_reserve_ledger_payout(&policy.allocator, &project, &id(&env, 6), &payout)
            .is_err());
        let grant = LedgerEntry {
            credit: id(&env, 4),
            debit: BalanceSource::Project,
            amount: 1,
        };
        assert!(client
            .try_post_ledger_entry(&policy.allocator, &project, &id(&env, 7), &grant)
            .is_err());

        client.append_ledger_migration(
            &policy.allocator,
            &project,
            &1,
            &second_batch,
            &empty(&env),
        );
        client.pause_contract(&owner);
        client.finish_ledger_migration(&owner, &project);
        client.finish_ledger_migration(&owner, &project);
        client.begin_ledger_migration(&owner, &project, &policy);
        client.append_ledger_migration(&policy.allocator, &project, &0, &first_batch, &tail);
        assert!(client.get_ledger_migration(&project).complete);
        assert_eq!(client.get_ledger_totals(&project).available, plan.amount);
        assert!(client
            .try_reserve_ledger_payout(&policy.allocator, &project, &id(&env, 6), &payout)
            .is_err());
        client.unpause_contract(&owner);
        client.reserve_ledger_payout(&policy.allocator, &project, &id(&env, 6), &payout);
        assert_eq!(
            client
                .get_ledger_balance(&project, &first.account)
                .available,
            first.amount - 1
        );
        assert!(client
            .try_allocate_cash_allowance(&ngo, &project, &recipient, &1, &currency, &None)
            .is_err());
    }

    #[test]
    fn rejects_an_import_with_duplicate_accounts_atomically() {
        let env = Env::default();
        let (client, owner, policy) = setup(&env);
        let project = 2;
        let row = LedgerMigrationEntry {
            account: id(&env, 1),
            amount: 1,
        };
        let tail = entry_commitment(&env, project, 1, &row, &empty(&env));
        let root = entry_commitment(&env, project, 0, &row, &tail);
        client.begin_ledger_migration(&owner, &project, &policy);
        client.plan_ledger_migration(
            &owner,
            &project,
            &LedgerMigrationPlan {
                source_digest: id(&env, 3),
                root,
                accounts: 2,
                amount: 2,
            },
        );
        assert!(client
            .try_append_ledger_migration(
                &policy.allocator,
                &project,
                &0,
                &vec![&env, row.clone(), row.clone()],
                &empty(&env),
            )
            .is_err());
        assert_eq!(
            client.get_ledger_balance(&project, &row.account),
            LedgerBalance::default()
        );
        assert_eq!(client.get_ledger_migration(&project).imported_accounts, 0);
    }

    #[test]
    fn native_migration_verifies_backing_before_enabling_payouts() {
        let env = Env::default();
        let (client, owner, mut policy) = setup(&env);
        let project = 12;
        let wallet = Address::generate(&env);
        let asset = env
            .register_stellar_asset_contract_v2(owner.clone())
            .address();
        let issuer = token::StellarAssetClient::new(&env, &asset);
        let currency = String::from_str(&env, "USDC");
        client.set_cash_withdrawal_funding(&owner, &project, &currency, &asset, &wallet);
        policy.custody = Custody::Native(NativeCustody {
            token: asset.clone(),
            wallet: wallet.clone(),
        });
        assert!(client
            .try_begin_ledger_migration(&owner, &13, &policy)
            .is_err());
        client.begin_ledger_migration(&owner, &project, &policy);
        let row = LedgerMigrationEntry {
            account: id(&env, 1),
            amount: 75,
        };
        let root = entry_commitment(&env, project, 0, &row, &empty(&env));
        client.plan_ledger_migration(
            &owner,
            &project,
            &LedgerMigrationPlan {
                source_digest: id(&env, 3),
                root,
                accounts: 1,
                amount: row.amount,
            },
        );
        client.append_ledger_migration(
            &policy.allocator,
            &project,
            &0,
            &vec![&env, row],
            &empty(&env),
        );
        issuer.mint(&wallet, &74);
        assert!(client
            .try_finish_ledger_migration(&owner, &project)
            .is_err());
        assert!(!client.get_ledger_migration(&project).complete);
        issuer.mint(&wallet, &1);
        client.finish_ledger_migration(&owner, &project);
        assert_eq!(token::Client::new(&env, &asset).balance(&wallet), 75);
        assert!(client
            .try_set_cash_withdrawal_funding(&owner, &14, &currency, &asset, &wallet)
            .is_err());
    }

    #[test]
    fn moves_the_reviewed_custody_balance_atomically_and_only_once() {
        let env = Env::default();
        let (client, owner, mut policy) = setup(&env);
        let project = 41_u64;
        let source = Address::generate(&env);
        let destination = Address::generate(&env);
        let asset = env.register_stellar_asset_contract_v2(owner.clone()).address();
        let issuer = token::StellarAssetClient::new(&env, &asset);
        let token = token::Client::new(&env, &asset);
        let currency = String::from_str(&env, "USDC");
        client.set_cash_withdrawal_funding(&owner, &project, &currency, &asset, &source);
        policy.custody = Custody::Native(NativeCustody { token: asset.clone(), wallet: destination.clone() });
        issuer.mint(&source, &83);
        issuer.mint(&destination, &100);
        assert!(client.try_begin_ledger_custody_migration(&owner, &project, &policy, &currency, &destination).is_err());
        client.begin_ledger_custody_migration(&owner, &project, &policy, &currency, &source);
        assert!(client.try_begin_ledger_migration(&owner, &project, &policy).is_err());
        let row = LedgerMigrationEntry { account: id(&env, 1), amount: 75 };
        let plan = LedgerMigrationPlan {
            source_digest: id(&env, 2),
            root: entry_commitment(&env, project, 0, &row, &empty(&env)),
            accounts: 1,
            amount: row.amount,
        };
        client.plan_ledger_migration(&owner, &project, &plan);
        assert!(client.try_finish_ledger_custody_migration(&owner, &project, &83).is_err());
        client.append_ledger_migration(&policy.allocator, &project, &0, &vec![&env, row], &empty(&env));
        assert!(client.try_finish_ledger_migration(&owner, &project).is_err());
        assert!(client.try_finish_ledger_custody_migration(&owner, &project, &82).is_err());

        let invocation = MockAuthInvoke {
            contract: &client.address,
            fn_name: "finish_ledger_custody_migration",
            args: (owner.clone(), project, 83_u128).into_val(&env),
            sub_invokes: &[],
        };
        env.mock_auths(&[
            MockAuth { address: &owner, invoke: &invocation },
            MockAuth { address: &policy.allocator, invoke: &invocation },
        ]);
        assert!(client.try_finish_ledger_custody_migration(&owner, &project, &83).is_err());
        assert_eq!((token.balance(&source), token.balance(&destination)), (83, 100));
        assert!(!client.get_ledger_migration(&project).complete);

        env.mock_all_auths();
        client.pause_contract(&owner);
        client.finish_ledger_custody_migration(&owner, &project, &83);
        client.finish_ledger_custody_migration(&owner, &project, &83);
        client.begin_ledger_custody_migration(&owner, &project, &policy, &currency, &source);
        assert!(client.try_finish_ledger_custody_migration(&owner, &project, &84).is_err());
        assert!(client.get_ledger_migration(&project).complete);
        assert_eq!(client.get_ledger_migration_custody(&project).unwrap().moved, Some(83));
        assert_eq!((token.balance(&source), token.balance(&destination)), (0, 183));
        assert_eq!(client.get_ledger_totals(&project).available, 75);
    }

    #[test]
    fn finishes_empty_legacy_custody_without_a_token_transfer() {
        let env = Env::default();
        let (client, owner, mut policy) = setup(&env);
        let project = 42;
        let source = Address::generate(&env);
        let destination = Address::generate(&env);
        let asset = env.register_stellar_asset_contract_v2(owner.clone()).address();
        let currency = String::from_str(&env, "USDC");
        client.set_cash_withdrawal_funding(&owner, &project, &currency, &asset, &source);
        policy.custody = Custody::Native(NativeCustody { token: asset, wallet: destination });
        client.begin_ledger_custody_migration(&owner, &project, &policy, &currency, &source);
        client.plan_ledger_migration(&owner, &project, &LedgerMigrationPlan {
            source_digest: id(&env, 2), root: empty(&env), accounts: 0, amount: 0,
        });
        client.finish_ledger_custody_migration(&owner, &project, &0);
        assert!(client.get_ledger_migration(&project).complete);
        assert_eq!(client.get_ledger_migration_custody(&project).unwrap().moved, Some(0));
    }

    #[test]
    fn moves_only_the_imported_share_and_enforces_the_other_projects_balance() {
        let env = Env::default();
        let (client, owner, mut policy) = setup(&env);
        let project = 43_u64;
        let source = Address::generate(&env);
        let destination = Address::generate(&env);
        let ngo = Address::generate(&env);
        let recipient = Address::generate(&env);
        let asset = env.register_stellar_asset_contract_v2(owner.clone()).address();
        let issuer = token::StellarAssetClient::new(&env, &asset);
        let token = token::Client::new(&env, &asset);
        let currency = String::from_str(&env, "USDC");
        policy.custody = Custody::Native(NativeCustody { token: asset, wallet: destination.clone() });
        client.add_role(&owner, &project, &ROLE_NGO, &ngo);
        client.allocate_cash_allowance(&ngo, &project, &recipient, &75, &currency, &None);

        let begin = MockAuthInvoke {
            contract: &client.address,
            fn_name: "begin_ledger_pool_migration",
            args: (owner.clone(), project, policy.clone(), currency.clone(), source.clone(), 25_u128).into_val(&env),
            sub_invokes: &[],
        };
        env.mock_auths(&[
            MockAuth { address: &owner, invoke: &begin },
            MockAuth { address: &policy.allocator, invoke: &begin },
            MockAuth { address: &destination, invoke: &begin },
        ]);
        assert!(client.try_begin_ledger_pool_migration(&owner, &project, &policy, &currency, &source, &25).is_err());
        env.mock_all_auths();
        client.begin_ledger_pool_migration(&owner, &project, &policy, &currency, &source, &25);
        assert!(client.try_begin_ledger_pool_migration(&owner, &project, &policy, &currency, &source, &24).is_err());
        assert!(client.try_begin_ledger_migration(&owner, &project, &policy).is_err());
        assert!(client.try_allocate_cash_allowance(&ngo, &project, &recipient, &1, &currency, &None).is_err());

        let row = LedgerMigrationEntry { account: id(&env, 1), amount: 75 };
        let plan = LedgerMigrationPlan {
            source_digest: id(&env, 2),
            root: entry_commitment(&env, project, 0, &row, &empty(&env)),
            accounts: 1,
            amount: row.amount,
        };
        client.plan_ledger_migration(&owner, &project, &plan);
        client.append_ledger_migration(&policy.allocator, &project, &0, &vec![&env, row.clone()], &empty(&env));
        issuer.mint(&destination, &100);
        issuer.mint(&source, &99);
        assert!(client.try_finish_ledger_migration(&owner, &project).is_err());
        assert!(client.try_finish_ledger_custody_migration(&owner, &project, &99).is_err());
        assert!(client.try_finish_ledger_pool_migration(&owner, &project).is_err());
        assert_eq!((token.balance(&source), token.balance(&destination)), (99, 100));
        assert!(!client.get_ledger_migration(&project).complete);
        issuer.mint(&source, &3);

        let finish = MockAuthInvoke {
            contract: &client.address,
            fn_name: "finish_ledger_pool_migration",
            args: (owner.clone(), project).into_val(&env),
            sub_invokes: &[],
        };
        env.mock_auths(&[
            MockAuth { address: &owner, invoke: &finish },
            MockAuth { address: &policy.allocator, invoke: &finish },
        ]);
        assert!(client.try_finish_ledger_pool_migration(&owner, &project).is_err());
        assert_eq!((token.balance(&source), token.balance(&destination)), (102, 100));
        env.mock_all_auths();
        client.finish_ledger_pool_migration(&owner, &project);
        client.finish_ledger_pool_migration(&owner, &project);
        assert_eq!((token.balance(&source), token.balance(&destination)), (27, 175));
        assert_eq!(client.get_ledger_balance(&project, &row.account).available, 75);
        assert_eq!(client.get_ledger_migration_custody(&project).unwrap().moved, Some(75));
    }

    #[test]
    fn requires_the_allocator_signature_and_rejects_an_existing_ledger() {
        let env = Env::default();
        let (client, owner, policy) = setup(&env);
        let project = 51_u64;
        env.mock_auths(&[MockAuth {
            address: &owner,
            invoke: &MockAuthInvoke {
                contract: &client.address,
                fn_name: "begin_ledger_migration",
                args: (owner.clone(), project, policy.clone()).into_val(&env),
                sub_invokes: &[],
            },
        }]);
        assert!(client
            .try_begin_ledger_migration(&owner, &project, &policy)
            .is_err());
        env.mock_all_auths();
        client.register_payment_ledger(&owner, &project, &policy);
        assert!(client
            .try_begin_ledger_migration(&owner, &project, &policy)
            .is_err());
        client.begin_ledger_migration(&owner, &52, &policy);
        client.plan_ledger_migration(
            &owner,
            &52,
            &LedgerMigrationPlan {
                source_digest: id(&env, 3),
                root: empty(&env),
                accounts: 0,
                amount: 0,
            },
        );
        client.finish_ledger_migration(&owner, &52);
        assert!(client.get_ledger_migration(&52).complete);
    }
}
