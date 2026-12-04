use soroban_sdk::{
    contracttype, token, Address, BytesN, Env, IntoVal, Map, String, Symbol, Val, Vec,
};

use crate::{
    check_paused, get_roles, is_valid_amount, is_valid_sum, read_cash_withdrawal_funding,
    require_role, ContractError, MAX_BATCH_LEN, ROLE_BENEFICIARY, ROLE_NGO, ROLE_VENDOR,
};

const BENEFICIARY_CASH_KEY: &str = "funded_cash_beneficiary";
const VENDOR_CASH_KEY: &str = "funded_cash_vendor";
const FUNDING_REFERENCE: &str = "funded_cash_batch_ref";
const CLAIM_REFERENCE: &str = "funded_cash_claim_ref";

pub fn persist<K: IntoVal<Env, Val>, V: IntoVal<Env, Val>>(env: &Env, key: &K, value: &V) {
    let storage = env.storage().persistent();
    storage.set(key, value);
    let lifetime = env.storage().max_ttl();
    storage.extend_ttl(key, lifetime / 2, lifetime);
}

#[contracttype]
#[derive(Clone)]
pub struct FundedCashAllocation {
    pub beneficiary: Address,
    pub amount: u64,
}

#[contracttype]
#[derive(Clone)]
pub struct FundedBeneficiaryCash {
    pub amount: u64,
    pub vendors: Map<Address, u64>,
}

#[contracttype]
pub struct CashFundingEvent {
    pub project_id: u64,
    pub currency: String,
    pub allocator: Address,
    pub source: Address,
    pub vendor: Address,
    pub asset: Address,
    pub custody: Address,
    pub amount: u64,
    pub allocations: Vec<FundedCashAllocation>,
    pub reference: BytesN<32>,
}

#[contracttype]
pub struct CashClaimEvent {
    pub project_id: u64,
    pub currency: String,
    pub beneficiary: Address,
    pub vendor: Address,
    pub amount: u64,
    pub reference: BytesN<32>,
}

fn position_key(
    env: &Env,
    name: &str,
    project: u64,
    address: &Address,
    currency: &String,
) -> (Symbol, u64, Address, String) {
    (
        Symbol::new(env, name),
        project,
        address.clone(),
        currency.clone(),
    )
}

pub fn fund(
    env: &Env,
    allocator: Address,
    project_id: u64,
    currency: String,
    source: Address,
    vendor: Address,
    allocations: Vec<FundedCashAllocation>,
    reference: BytesN<32>,
) -> Result<(), ContractError> {
    check_paused(env)?;
    require_role(env, &allocator, &project_id, ROLE_NGO)?;
    let funding = read_cash_withdrawal_funding(env, project_id, &currency)?;
    let roles = get_roles(env, &project_id);
    if source == funding.custody
        || source == env.current_contract_address()
        || vendor == funding.custody
        || !roles.vendors.contains(&vendor)
        || allocations.is_empty()
        || allocations.len() > MAX_BATCH_LEN
    {
        return Err(ContractError::InvalidInput);
    }

    let storage = env.storage().persistent();
    let reference_key = (
        Symbol::new(env, FUNDING_REFERENCE),
        project_id,
        reference.clone(),
    );
    if storage.has(&reference_key) {
        return Err(ContractError::InvalidInput);
    }
    let mut amount = 0;
    let mut seen = Map::<Address, bool>::new(env);
    for allocation in allocations.iter() {
        let beneficiary = allocation.beneficiary;
        is_valid_amount(allocation.amount)?;
        if beneficiary == vendor
            || beneficiary == funding.custody
            || !roles.beneficiaries.contains(&beneficiary)
            || seen.contains_key(beneficiary.clone())
        {
            return Err(ContractError::InvalidInput);
        }
        seen.set(beneficiary.clone(), true);
        amount = is_valid_sum(amount, allocation.amount)?;
        let key = position_key(
            env,
            BENEFICIARY_CASH_KEY,
            project_id,
            &beneficiary,
            &currency,
        );
        let mut cash: FundedBeneficiaryCash = storage.get(&key).unwrap_or(FundedBeneficiaryCash {
            amount: 0,
            vendors: Map::new(env),
        });
        let vendor_amount = is_valid_sum(
            cash.vendors.get(vendor.clone()).unwrap_or(0),
            allocation.amount,
        )?;
        cash.amount = is_valid_sum(cash.amount, allocation.amount)?;
        cash.vendors.set(vendor.clone(), vendor_amount);
        persist(env, &key, &cash);
    }

    if source != allocator {
        source.require_auth();
    }
    let tokens = token::Client::new(env, &funding.asset);
    let custody_before = tokens.balance(&funding.custody);
    tokens.transfer(&source, &funding.custody, &i128::from(amount));
    if tokens.balance(&funding.custody).checked_sub(custody_before) != Some(i128::from(amount)) {
        return Err(ContractError::StorageCorruption);
    }
    persist(env, &reference_key, &true);
    env.events().publish(
        (Symbol::new(env, "cash_funded"),),
        CashFundingEvent {
            project_id,
            currency,
            allocator,
            source,
            vendor,
            asset: funding.asset,
            custody: funding.custody,
            amount,
            allocations,
            reference,
        },
    );
    Ok(())
}

pub fn claim(
    env: &Env,
    beneficiary: Address,
    project_id: u64,
    currency: String,
    amount: u64,
    vendor: Address,
    reference: BytesN<32>,
) -> Result<(), ContractError> {
    check_paused(env)?;
    require_role(env, &beneficiary, &project_id, ROLE_BENEFICIARY)?;
    is_valid_amount(amount)?;
    read_cash_withdrawal_funding(env, project_id, &currency)?;
    if beneficiary == vendor || !get_roles(env, &project_id).vendors.contains(&vendor) {
        return Err(ContractError::Unauthorized);
    }

    let storage = env.storage().persistent();
    let reference_key = (
        Symbol::new(env, CLAIM_REFERENCE),
        project_id,
        beneficiary.clone(),
        reference.clone(),
    );
    if storage.has(&reference_key) {
        return Err(ContractError::InvalidInput);
    }
    let beneficiary_key = position_key(
        env,
        BENEFICIARY_CASH_KEY,
        project_id,
        &beneficiary,
        &currency,
    );
    let mut position: FundedBeneficiaryCash = storage
        .get(&beneficiary_key)
        .ok_or(ContractError::AllowanceNotFound)?;
    let vendor_amount = position.vendors.get(vendor.clone()).unwrap_or(0);
    let remaining = vendor_amount
        .checked_sub(amount)
        .ok_or(ContractError::InsufficientFunds)?;
    position.amount = position
        .amount
        .checked_sub(amount)
        .ok_or(ContractError::StorageCorruption)?;
    update_vendor(&mut position, vendor.clone(), remaining);

    let vendor_key = position_key(env, VENDOR_CASH_KEY, project_id, &vendor, &currency);
    let next_vendor = is_valid_sum(storage.get::<_, u64>(&vendor_key).unwrap_or(0), amount)?;
    persist(env, &beneficiary_key, &position);
    persist(env, &vendor_key, &next_vendor);
    persist(env, &reference_key, &true);
    env.events().publish(
        (Symbol::new(env, "funded_cash_claimed"),),
        CashClaimEvent {
            project_id,
            currency,
            beneficiary,
            vendor,
            amount,
            reference,
        },
    );
    Ok(())
}

fn update_vendor(position: &mut FundedBeneficiaryCash, vendor: Address, balance: u64) {
    if balance == 0 {
        position.vendors.remove(vendor);
    } else {
        position.vendors.set(vendor, balance);
    }
}

pub fn debit(
    env: &Env,
    project: u64,
    currency: &String,
    address: &Address,
    role: u32,
    amount: u64,
) -> Result<(), ContractError> {
    let storage = env.storage().persistent();
    if role == ROLE_VENDOR {
        let key = position_key(env, VENDOR_CASH_KEY, project, address, currency);
        let available: u64 = storage.get(&key).ok_or(ContractError::AllowanceNotFound)?;
        persist(
            env,
            &key,
            &available
                .checked_sub(amount)
                .ok_or(ContractError::InsufficientFunds)?,
        );
        return Ok(());
    }
    let key = position_key(env, BENEFICIARY_CASH_KEY, project, address, currency);
    let mut position: FundedBeneficiaryCash =
        storage.get(&key).ok_or(ContractError::AllowanceNotFound)?;
    position.amount = position
        .amount
        .checked_sub(amount)
        .ok_or(ContractError::InsufficientFunds)?;
    let mut remaining = amount;
    for (vendor, balance) in position.vendors.clone().iter() {
        let debit = remaining.min(balance);
        update_vendor(&mut position, vendor, balance - debit);
        remaining -= debit;
        if remaining == 0 {
            break;
        }
    }
    if remaining != 0 {
        return Err(ContractError::StorageCorruption);
    }
    persist(env, &key, &position);
    Ok(())
}

pub fn balance(
    env: &Env,
    project: u64,
    currency: &String,
    address: &Address,
    role: u32,
) -> Result<u64, ContractError> {
    let storage = env.storage().persistent();
    match role {
        ROLE_VENDOR => Ok(storage
            .get(&position_key(
                env,
                VENDOR_CASH_KEY,
                project,
                address,
                currency,
            ))
            .unwrap_or(0)),
        ROLE_BENEFICIARY => Ok(storage
            .get::<_, FundedBeneficiaryCash>(&position_key(
                env,
                BENEFICIARY_CASH_KEY,
                project,
                address,
                currency,
            ))
            .map_or(0, |position| position.amount)),
        _ => Err(ContractError::InvalidRole),
    }
}
