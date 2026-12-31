// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Request-level input validation for [`crate::dispatch`].

use std::collections::HashSet;

use surge_network::Network;

use crate::common::catalog::DispatchCatalog;
use crate::common::costs::{
    resolve_generator_economics_for_period, validate_storage_offer_curve_points,
};
use crate::common::spec::DispatchProblemSpec;
use crate::dispatch::{CommitmentMode, IndexedCommitmentOptions};
use crate::error::ScedError;
use crate::request::{NormalizedDispatchRequest, SecurityEmbedding};

pub(crate) fn validate_dispatch_request_inputs(
    network: &Network,
    normalized: &NormalizedDispatchRequest,
) -> Result<(), ScedError> {
    let problem_spec = normalized.problem_spec();
    let catalog = DispatchCatalog::from_network(network, &normalized.input.dispatchable_loads);
    let n_in_service_gens = catalog.in_service_gen_indices.len();
    let n_buses = network.buses.len();

    validate_load_profiles(network, &problem_spec)?;
    validate_ac_bus_load_profiles(network, &problem_spec)?;
    validate_generator_dispatch_economics(network, &problem_spec, &catalog)?;
    validate_generator_profile_targets(network, &problem_spec)?;
    validate_branch_derate_profiles(network, &problem_spec)?;
    validate_hvdc_derate_profiles(network, &problem_spec)?;
    validate_initial_state(network, &problem_spec, n_in_service_gens)?;
    validate_reserve_configuration(network, &problem_spec)?;
    validate_virtual_bids(network, &problem_spec)?;
    validate_area_configuration(&problem_spec, n_in_service_gens, n_buses)?;
    validate_security_screening(network, normalized)?;
    validate_commitment_inputs(
        network,
        &normalized.commitment,
        problem_spec.n_periods,
        &catalog.in_service_gen_indices,
    )?;
    validate_startup_window_limits(&problem_spec, n_in_service_gens)?;
    validate_energy_window_limits(&problem_spec, n_in_service_gens)?;
    validate_peak_demand_charges(&problem_spec, n_in_service_gens)?;
    validate_commitment_constraints(&problem_spec, n_in_service_gens)?;
    validate_storage_inputs(network, &problem_spec)?;
    Ok(())
}

fn validate_generator_dispatch_economics(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
    catalog: &DispatchCatalog,
) -> Result<(), ScedError> {
    for &global_gen_idx in &catalog.in_service_gen_indices {
        let generator = &network.generators[global_gen_idx];
        if generator.is_storage() {
            validate_storage_dispatch_economics(global_gen_idx, generator)?;
            continue;
        }

        let missing_period = (0..problem_spec.n_periods).find(|&period| {
            resolve_generator_economics_for_period(
                global_gen_idx,
                period,
                generator,
                problem_spec.offer_schedules,
                Some(generator.pmax),
            )
            .is_none()
        });

        if let Some(period) = missing_period
            && generator.cost.is_none()
        {
            return if problem_spec.offer_schedules.contains_key(&global_gen_idx) {
                Err(ScedError::InvalidInput(format!(
                    "generator {global_gen_idx} (bus {}) is missing dispatch economics for period {period}; provide Generator.cost or an offer_schedules override for every period",
                    generator.bus
                )))
            } else {
                Err(ScedError::MissingCost {
                    gen_idx: global_gen_idx,
                    bus: generator.bus,
                })
            };
        }
    }
    Ok(())
}

fn validate_storage_dispatch_economics(
    global_gen_idx: usize,
    generator: &surge_network::network::Generator,
) -> Result<(), ScedError> {
    let Some(storage) = generator.storage.as_ref() else {
        return Ok(());
    };

    match storage.dispatch_mode {
        surge_network::network::StorageDispatchMode::CostMinimization => Ok(()),
        surge_network::network::StorageDispatchMode::SelfSchedule => {
            if let Some(points) = storage.discharge_offer.as_deref() {
                validate_storage_offer_curve_points(
                    points,
                    &format!("storage generator {global_gen_idx} discharge_offer"),
                )
                .map_err(ScedError::InvalidInput)?;
            }
            if let Some(points) = storage.charge_bid.as_deref() {
                validate_storage_offer_curve_points(
                    points,
                    &format!("storage generator {global_gen_idx} charge_bid"),
                )
                .map_err(ScedError::InvalidInput)?;
            }
            Ok(())
        }
        surge_network::network::StorageDispatchMode::OfferCurve => {
            if let Some(points) = storage.discharge_offer.as_deref() {
                validate_storage_offer_curve_points(
                    points,
                    &format!("storage generator {global_gen_idx} discharge_offer"),
                )
                .map_err(ScedError::InvalidInput)?;
            }
            if let Some(points) = storage.charge_bid.as_deref() {
                validate_storage_offer_curve_points(
                    points,
                    &format!("storage generator {global_gen_idx} charge_bid"),
                )
                .map_err(ScedError::InvalidInput)?;
            }
            if generator.pmax > 0.0 && storage.discharge_offer.is_none() {
                return Err(ScedError::InvalidInput(format!(
                    "storage generator {global_gen_idx} in OfferCurve mode requires discharge_offer when pmax > 0"
                )));
            }
            if generator.pmin < 0.0 && storage.charge_bid.is_none() {
                return Err(ScedError::InvalidInput(format!(
                    "storage generator {global_gen_idx} in OfferCurve mode requires charge_bid when pmin < 0"
                )));
            }
            Ok(())
        }
    }
}

fn validate_exact_length(
    context: &str,
    actual_len: usize,
    expected_len: usize,
) -> Result<(), ScedError> {
    if actual_len != expected_len {
        return Err(ScedError::InvalidInput(format!(
            "{context} length {actual_len} does not match n_periods {expected_len}"
        )));
    }
    Ok(())
}

fn validate_profile_collection_length(
    context: &str,
    declared_timesteps: usize,
    expected_timesteps: usize,
) -> Result<(), ScedError> {
    if declared_timesteps != expected_timesteps {
        return Err(ScedError::InvalidInput(format!(
            "{context}.n_timesteps {declared_timesteps} does not match n_periods {expected_timesteps}"
        )));
    }
    Ok(())
}

fn validate_load_profiles(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    if !problem_spec.load_profiles.profiles.is_empty() {
        validate_profile_collection_length(
            "load_profiles",
            problem_spec.load_profiles.n_timesteps,
            problem_spec.n_periods,
        )?;
    }
    let bus_map = network.bus_index_map();
    let mut seen = HashSet::new();
    for profile in &problem_spec.load_profiles.profiles {
        if !seen.insert(profile.bus) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate load profile for bus {}",
                profile.bus
            )));
        }
        if !bus_map.contains_key(&profile.bus) {
            return Err(ScedError::InvalidInput(format!(
                "unknown bus {} in load_profiles",
                profile.bus
            )));
        }
        validate_exact_length(
            &format!("load profile for bus {}", profile.bus),
            profile.load_mw.len(),
            problem_spec.n_periods,
        )?;
        for (period, &load_mw) in profile.load_mw.iter().enumerate() {
            if !load_mw.is_finite() {
                return Err(ScedError::InvalidInput(format!(
                    "load profile for bus {} has non-finite value at period {}",
                    profile.bus, period
                )));
            }
        }
    }
    Ok(())
}

fn validate_ac_bus_load_profiles(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    let bus_map = network.bus_index_map();
    let active_load_profile_buses: HashSet<u32> = problem_spec
        .load_profiles
        .profiles
        .iter()
        .map(|profile| profile.bus)
        .collect();
    let mut seen = HashSet::new();
    for profile in &problem_spec.ac_bus_load_profiles.profiles {
        if !seen.insert(profile.bus_number) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate AC bus load profile for bus {}",
                profile.bus_number
            )));
        }
        if !bus_map.contains_key(&profile.bus_number) {
            return Err(ScedError::InvalidInput(format!(
                "unknown bus {} in ac_bus_load_profiles",
                profile.bus_number
            )));
        }
        if profile.p_mw.is_none() && profile.q_mvar.is_none() {
            return Err(ScedError::InvalidInput(format!(
                "AC bus load profile for bus {} must provide at least one of p_mw or q_mvar",
                profile.bus_number
            )));
        }
        if profile.p_mw.is_some() && active_load_profile_buses.contains(&profile.bus_number) {
            return Err(ScedError::InvalidInput(format!(
                "AC bus load profile for bus {} duplicates the active-power source from load_profiles; use either load_profiles or ac_bus_load_profiles.p_mw for that bus",
                profile.bus_number
            )));
        }
        if let Some(p_mw) = profile.p_mw.as_ref() {
            validate_exact_length(
                &format!("ac_bus_load_profiles[bus={}].p_mw", profile.bus_number),
                p_mw.len(),
                problem_spec.n_periods,
            )?;
            for (period, &value_mw) in p_mw.iter().enumerate() {
                if !value_mw.is_finite() {
                    return Err(ScedError::InvalidInput(format!(
                        "ac_bus_load_profiles[bus={}].p_mw[{period}] must be finite",
                        profile.bus_number
                    )));
                }
            }
        }
        if let Some(q_mvar) = profile.q_mvar.as_ref() {
            validate_exact_length(
                &format!("ac_bus_load_profiles[bus={}].q_mvar", profile.bus_number),
                q_mvar.len(),
                problem_spec.n_periods,
            )?;
            for (period, &value_mvar) in q_mvar.iter().enumerate() {
                if !value_mvar.is_finite() {
                    return Err(ScedError::InvalidInput(format!(
                        "ac_bus_load_profiles[bus={}].q_mvar[{period}] must be finite",
                        profile.bus_number
                    )));
                }
            }
        }
    }

    Ok(())
}

fn validate_generator_profile_targets(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    let gen_index_by_id = network.gen_index_by_id();

    if !problem_spec.gen_derate_profiles.profiles.is_empty() {
        validate_profile_collection_length(
            "gen_derate_profiles",
            problem_spec.gen_derate_profiles.n_timesteps,
            problem_spec.n_periods,
        )?;
    }
    let mut seen_derates = HashSet::new();
    for profile in &problem_spec.gen_derate_profiles.profiles {
        if !seen_derates.insert(profile.generator_id.clone()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate generator derate profile for generator_id {}",
                profile.generator_id
            )));
        }
        if !gen_index_by_id.contains_key(&profile.generator_id) {
            return Err(ScedError::InvalidInput(format!(
                "unknown generator_id {} in generator derate profiles",
                profile.generator_id
            )));
        }
        validate_exact_length(
            &format!(
                "generator derate profile for generator_id {}",
                profile.generator_id
            ),
            profile.derate_factors.len(),
            problem_spec.n_periods,
        )?;
        for (period, &derate) in profile.derate_factors.iter().enumerate() {
            if !(0.0..=1.0).contains(&derate) {
                return Err(ScedError::InvalidInput(format!(
                    "invalid generator derate factor {} for generator_id {} at period {}; expected 0.0..=1.0",
                    derate, profile.generator_id, period
                )));
            }
        }
    }

    if !problem_spec.renewable_profiles.profiles.is_empty() {
        validate_profile_collection_length(
            "renewable_profiles",
            problem_spec.renewable_profiles.n_timesteps,
            problem_spec.n_periods,
        )?;
    }
    let mut seen_renewables = HashSet::new();
    for profile in &problem_spec.renewable_profiles.profiles {
        if !seen_renewables.insert(profile.generator_id.clone()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate renewable profile for generator_id {}",
                profile.generator_id
            )));
        }
        for (period, &capacity_factor) in profile.capacity_factors.iter().enumerate() {
            if !(0.0..=1.0).contains(&capacity_factor) {
                return Err(ScedError::InvalidInput(format!(
                    "invalid renewable capacity factor {} for generator_id {} at period {}; expected 0.0..=1.0",
                    capacity_factor, profile.generator_id, period
                )));
            }
        }
        if !gen_index_by_id.contains_key(&profile.generator_id) {
            return Err(ScedError::InvalidInput(format!(
                "unknown generator_id {} in renewable profiles",
                profile.generator_id
            )));
        }
        validate_exact_length(
            &format!(
                "renewable profile for generator_id {}",
                profile.generator_id
            ),
            profile.capacity_factors.len(),
            problem_spec.n_periods,
        )?;
    }

    Ok(())
}

fn validate_branch_derate_profiles(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    if !problem_spec.branch_derate_profiles.profiles.is_empty() {
        validate_profile_collection_length(
            "branch_derate_profiles",
            problem_spec.branch_derate_profiles.n_timesteps,
            problem_spec.n_periods,
        )?;
    }
    let branch_map = network.branch_index_map();
    let mut seen = HashSet::new();
    for profile in &problem_spec.branch_derate_profiles.profiles {
        let key = (profile.from_bus, profile.to_bus, profile.circuit.clone());
        if !seen.insert(key.clone()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate branch derate profile for branch ({}, {}, {})",
                profile.from_bus, profile.to_bus, profile.circuit
            )));
        }
        if !branch_map.contains_key(&key) {
            return Err(ScedError::InvalidInput(format!(
                "unknown branch ({}, {}, {}) in branch_derate_profiles",
                profile.from_bus, profile.to_bus, profile.circuit
            )));
        }
        validate_exact_length(
            &format!(
                "branch derate profile for branch ({}, {}, {})",
                profile.from_bus, profile.to_bus, profile.circuit
            ),
            profile.derate_factors.len(),
            problem_spec.n_periods,
        )?;
        for (period, &derate) in profile.derate_factors.iter().enumerate() {
            // Factors below 0 are illegal. Factors above 1 act as uprates
            // (e.g. relaxing a thermal limit to absorb DC-stage slack
            // before AC SCED takes over). Reject NaN/negative only.
            if !derate.is_finite() || derate < 0.0 {
                return Err(ScedError::InvalidInput(format!(
                    "invalid branch derate factor {} for branch ({}, {}, {}) at period {}; expected finite >= 0.0",
                    derate, profile.from_bus, profile.to_bus, profile.circuit, period
                )));
            }
        }
    }
    Ok(())
}

fn validate_hvdc_derate_profiles(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    if !problem_spec.hvdc_derate_profiles.profiles.is_empty() {
        validate_profile_collection_length(
            "hvdc_derate_profiles",
            problem_spec.hvdc_derate_profiles.n_timesteps,
            problem_spec.n_periods,
        )?;
    }
    let dc_names: HashSet<&str> = network
        .hvdc
        .links
        .iter()
        .filter_map(|link| link.as_lcc().map(|line| line.name.as_str()))
        .collect();
    let mut seen = HashSet::new();
    for profile in &problem_spec.hvdc_derate_profiles.profiles {
        if !seen.insert(profile.name.clone()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate hvdc derate profile for line {}",
                profile.name
            )));
        }
        if !dc_names.contains(profile.name.as_str()) {
            return Err(ScedError::InvalidInput(format!(
                "unknown HVDC line {} in hvdc_derate_profiles",
                profile.name
            )));
        }
        validate_exact_length(
            &format!("HVDC derate profile for line {}", profile.name),
            profile.derate_factors.len(),
            problem_spec.n_periods,
        )?;
        for (period, &derate) in profile.derate_factors.iter().enumerate() {
            if !(0.0..=1.0).contains(&derate) {
                return Err(ScedError::InvalidInput(format!(
                    "invalid HVDC derate factor {} for line {} at period {}; expected 0.0..=1.0",
                    derate, profile.name, period
                )));
            }
        }
    }
    Ok(())
}

fn validate_initial_state(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
) -> Result<(), ScedError> {
    if let Some(prev_dispatch_mw) = problem_spec.initial_state.prev_dispatch_mw.as_ref() {
        if prev_dispatch_mw.len() != n_in_service_gens {
            return Err(ScedError::InvalidInput(format!(
                "prev_dispatch_mw length {} does not match in-service generator count {}",
                prev_dispatch_mw.len(),
                n_in_service_gens
            )));
        }
        if let Some(mask) = problem_spec.initial_state.prev_dispatch_mask.as_ref()
            && mask.len() != n_in_service_gens
        {
            return Err(ScedError::InvalidInput(format!(
                "prev_dispatch_mw mask length {} does not match in-service generator count {}",
                mask.len(),
                n_in_service_gens
            )));
        }
        for gen_idx in 0..n_in_service_gens {
            if let Some(pg_mw) = problem_spec.initial_state.prev_dispatch_at(gen_idx)
                && !pg_mw.is_finite()
            {
                return Err(ScedError::InvalidInput(format!(
                    "prev_dispatch_mw has non-finite value at generator {}",
                    gen_idx
                )));
            }
        }
    }
    if let Some(prev_hvdc_dispatch_mw) = problem_spec.initial_state.prev_hvdc_dispatch_mw.as_ref() {
        let expected_len = problem_spec.hvdc_links.len();
        if prev_hvdc_dispatch_mw.len() != expected_len {
            return Err(ScedError::InvalidInput(format!(
                "prev_hvdc_dispatch_mw length {} does not match hvdc_links count {}",
                prev_hvdc_dispatch_mw.len(),
                expected_len
            )));
        }
        if let Some(mask) = problem_spec.initial_state.prev_hvdc_dispatch_mask.as_ref()
            && mask.len() != expected_len
        {
            return Err(ScedError::InvalidInput(format!(
                "prev_hvdc_dispatch_mw mask length {} does not match hvdc_links count {}",
                mask.len(),
                expected_len
            )));
        }
        for link_idx in 0..expected_len {
            if let Some(dispatch_mw) = problem_spec.initial_state.prev_hvdc_dispatch_at(link_idx)
                && !dispatch_mw.is_finite()
            {
                return Err(ScedError::InvalidInput(format!(
                    "prev_hvdc_dispatch_mw has non-finite value at HVDC link {}",
                    link_idx
                )));
            }
        }
    }
    if let Some(storage_soc_override) = problem_spec.initial_state.storage_soc_override.as_ref() {
        for (&gen_idx, &soc_mwh) in storage_soc_override {
            let Some(generator) = network.generators.get(gen_idx) else {
                return Err(ScedError::InvalidInput(format!(
                    "storage_soc_override references unknown generator index {}",
                    gen_idx
                )));
            };
            if !generator.is_storage() {
                return Err(ScedError::InvalidInput(format!(
                    "storage_soc_override generator index {} is not a storage unit",
                    gen_idx
                )));
            }
            if !soc_mwh.is_finite() {
                return Err(ScedError::InvalidInput(format!(
                    "storage_soc_override for generator index {} is non-finite",
                    gen_idx
                )));
            }
        }
    }
    Ok(())
}

fn validate_reserve_configuration(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    let mut product_ids = HashSet::new();
    let mut system_requirement_product_ids = HashSet::new();
    let bus_map = network.bus_index_map();
    for product in problem_spec.reserve_products {
        if product.id.is_empty() {
            return Err(ScedError::InvalidInput(
                "reserve_products entries require a non-empty id".to_string(),
            ));
        }
        if !product_ids.insert(product.id.as_str()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate reserve product id {}",
                product.id
            )));
        }
    }
    for product in problem_spec.reserve_products {
        let mut seen_balance = HashSet::new();
        for dep in &product.balance_products {
            if dep.is_empty() {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} has an empty balance_products entry",
                    product.id
                )));
            }
            if dep == &product.id {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} cannot list itself in balance_products",
                    product.id
                )));
            }
            if !product_ids.contains(dep.as_str()) {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} balance_products references unknown product_id {}",
                    product.id, dep
                )));
            }
            if !seen_balance.insert(dep.as_str()) {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} balance_products contains duplicate product_id {}",
                    product.id, dep
                )));
            }
        }
        let mut seen_shared = HashSet::new();
        for dep in &product.shared_limit_products {
            if dep.is_empty() {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} has an empty shared_limit_products entry",
                    product.id
                )));
            }
            if dep == &product.id {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} cannot list itself in shared_limit_products",
                    product.id
                )));
            }
            if !product_ids.contains(dep.as_str()) {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} shared_limit_products references unknown product_id {}",
                    product.id, dep
                )));
            }
            if !seen_shared.insert(dep.as_str()) {
                return Err(ScedError::InvalidInput(format!(
                    "reserve product {} shared_limit_products contains duplicate product_id {}",
                    product.id, dep
                )));
            }
        }
    }

    for requirement in problem_spec.system_reserve_requirements {
        if !system_requirement_product_ids.insert(requirement.product_id.as_str()) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate system reserve requirement for product {}",
                requirement.product_id
            )));
        }
        if !product_ids.contains(requirement.product_id.as_str()) {
            return Err(ScedError::InvalidInput(format!(
                "system_reserve_requirements references unknown product_id {}",
                requirement.product_id
            )));
        }
        if !(requirement.requirement_mw.is_finite() && requirement.requirement_mw >= 0.0) {
            return Err(ScedError::InvalidInput(format!(
                "system reserve requirement for product {} must be finite and >= 0, got {}",
                requirement.product_id, requirement.requirement_mw
            )));
        }
        if let Some(per_period_mw) = requirement.per_period_mw.as_ref() {
            validate_exact_length(
                &format!(
                    "system reserve per-period requirement for product {}",
                    requirement.product_id
                ),
                per_period_mw.len(),
                problem_spec.n_periods,
            )?;
            for (period, &requirement_mw) in per_period_mw.iter().enumerate() {
                if !(requirement_mw.is_finite() && requirement_mw >= 0.0) {
                    return Err(ScedError::InvalidInput(format!(
                        "system reserve requirement for product {} has invalid value {} at period {}; expected finite and >= 0",
                        requirement.product_id, requirement_mw, period
                    )));
                }
            }
        }
    }

    for requirement in problem_spec.zonal_reserve_requirements {
        if !product_ids.contains(requirement.product_id.as_str()) {
            return Err(ScedError::InvalidInput(format!(
                "zonal_reserve_requirements references unknown product_id {}",
                requirement.product_id
            )));
        }
        if !(requirement.requirement_mw.is_finite() && requirement.requirement_mw >= 0.0) {
            return Err(ScedError::InvalidInput(format!(
                "zonal reserve requirement for product {} in zone {} must be finite and >= 0, got {}",
                requirement.product_id, requirement.zone_id, requirement.requirement_mw
            )));
        }
        if let Some(per_period_mw) = requirement.per_period_mw.as_ref() {
            validate_exact_length(
                &format!(
                    "zonal reserve per-period requirement for product {} zone {}",
                    requirement.product_id, requirement.zone_id
                ),
                per_period_mw.len(),
                problem_spec.n_periods,
            )?;
            for (period, &requirement_mw) in per_period_mw.iter().enumerate() {
                if !(requirement_mw.is_finite() && requirement_mw >= 0.0) {
                    return Err(ScedError::InvalidInput(format!(
                        "zonal reserve requirement for product {} zone {} has invalid value {} at period {}; expected finite and >= 0",
                        requirement.product_id, requirement.zone_id, requirement_mw, period
                    )));
                }
            }
        }
        if let Some(cost) = requirement.shortfall_cost_per_unit
            && !(cost.is_finite() && cost >= 0.0)
        {
            return Err(ScedError::InvalidInput(format!(
                "zonal reserve shortfall cost for product {} in zone {} must be finite and >= 0, got {}",
                requirement.product_id, requirement.zone_id, cost
            )));
        }
        if let Some(coeff) = requirement.served_dispatchable_load_coefficient
            && !(coeff.is_finite() && coeff >= 0.0)
        {
            return Err(ScedError::InvalidInput(format!(
                "zonal reserve served_dispatchable_load_coefficient for product {} in zone {} must be finite and >= 0, got {}",
                requirement.product_id, requirement.zone_id, coeff
            )));
        }
        if let Some(coeff) = requirement.largest_generator_dispatch_coefficient
            && !(coeff.is_finite() && coeff >= 0.0)
        {
            return Err(ScedError::InvalidInput(format!(
                "zonal reserve largest_generator_dispatch_coefficient for product {} in zone {} must be finite and >= 0, got {}",
                requirement.product_id, requirement.zone_id, coeff
            )));
        }
        if let Some(participant_bus_numbers) = requirement.participant_bus_numbers.as_ref() {
            let mut seen_buses = HashSet::new();
            for &bus_number in participant_bus_numbers {
                if !bus_map.contains_key(&bus_number) {
                    return Err(ScedError::InvalidInput(format!(
                        "zonal reserve requirement for product {} zone {} references unknown participant bus {}",
                        requirement.product_id, requirement.zone_id, bus_number
                    )));
                }
                if !seen_buses.insert(bus_number) {
                    return Err(ScedError::InvalidInput(format!(
                        "zonal reserve requirement for product {} zone {} contains duplicate participant bus {}",
                        requirement.product_id, requirement.zone_id, bus_number
                    )));
                }
            }
        }
    }

    Ok(())
}

fn validate_virtual_bids(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    let bus_map = network.bus_index_map();
    let mut seen: HashSet<(&str, u32, usize)> = HashSet::new();
    for bid in problem_spec.virtual_bids {
        if !seen.insert((bid.position_id.as_str(), bid.bus, bid.period)) {
            return Err(ScedError::InvalidInput(format!(
                "duplicate virtual bid position_id {} at bus {} period {}",
                bid.position_id, bid.bus, bid.period
            )));
        }
        if !bus_map.contains_key(&bid.bus) {
            return Err(ScedError::InvalidInput(format!(
                "virtual bid {} references unknown bus {}",
                bid.position_id, bid.bus
            )));
        }
        if bid.period >= problem_spec.n_periods {
            return Err(ScedError::InvalidInput(format!(
                "virtual bid {} period {} is out of range for n_periods {}",
                bid.position_id, bid.period, problem_spec.n_periods
            )));
        }
        if !(bid.mw_limit.is_finite() && bid.mw_limit >= 0.0) {
            return Err(ScedError::InvalidInput(format!(
                "virtual bid {} has invalid mw_limit {}; expected finite and >= 0",
                bid.position_id, bid.mw_limit
            )));
        }
        if !bid.price_per_mwh.is_finite() {
            return Err(ScedError::InvalidInput(format!(
                "virtual bid {} has non-finite price_per_mwh {}",
                bid.position_id, bid.price_per_mwh
            )));
        }
    }
    Ok(())
}

fn validate_area_configuration(
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
    n_buses: usize,
) -> Result<(), ScedError> {
    if !problem_spec.generator_area.is_empty()
        && problem_spec.generator_area.len() != n_in_service_gens
    {
        return Err(ScedError::InvalidInput(format!(
            "generator_area length {} does not match in-service generator count {}",
            problem_spec.generator_area.len(),
            n_in_service_gens
        )));
    }
    if !problem_spec.load_area.is_empty() && problem_spec.load_area.len() != n_buses {
        return Err(ScedError::InvalidInput(format!(
            "load_area length {} does not match bus count {}",
            problem_spec.load_area.len(),
            n_buses
        )));
    }
    if problem_spec
        .regulation_eligible
        .is_some_and(|flags| flags.len() != n_in_service_gens)
    {
        return Err(ScedError::InvalidInput(format!(
            "regulation_eligible length {} does not match in-service generator count {}",
            problem_spec
                .regulation_eligible
                .expect("regulation_eligible checked is_some_and above")
                .len(),
            n_in_service_gens
        )));
    }
    if !problem_spec.zonal_reserve_requirements.is_empty()
        && problem_spec.generator_area.is_empty()
        && problem_spec
            .zonal_reserve_requirements
            .iter()
            .any(|req| !req.has_explicit_participant_buses())
    {
        return Err(ScedError::InvalidInput(
            "zonal_reserve_requirements require generator_area to be provided".to_string(),
        ));
    }
    if let Some(tie_line_limits) = problem_spec.tie_line_limits {
        if problem_spec.load_area.is_empty() {
            return Err(ScedError::InvalidInput(
                "tie_line_limits require load_area to be provided".to_string(),
            ));
        }
        let known_areas: HashSet<usize> = problem_spec.load_area.iter().copied().collect();
        for (&(from_area, to_area), &limit_mw) in &tie_line_limits.limits_mw {
            if from_area == to_area {
                return Err(ScedError::InvalidInput(format!(
                    "tie-line limit ({from_area}, {to_area}) must span two distinct areas"
                )));
            }
            if !(limit_mw.is_finite() && limit_mw >= 0.0) {
                return Err(ScedError::InvalidInput(format!(
                    "tie-line limit ({from_area}, {to_area}) must be finite and >= 0, got {limit_mw}"
                )));
            }
            if !known_areas.contains(&from_area) || !known_areas.contains(&to_area) {
                return Err(ScedError::InvalidInput(format!(
                    "tie-line limit ({from_area}, {to_area}) references an area that is not present in load_area"
                )));
            }
        }
    }
    Ok(())
}

fn validate_security_screening(
    network: &Network,
    normalized: &NormalizedDispatchRequest,
) -> Result<(), ScedError> {
    let Some(security) = normalized.security.as_ref() else {
        return Ok(());
    };

    if !security.violation_tolerance_pu.is_finite() || security.violation_tolerance_pu < 0.0 {
        return Err(ScedError::InvalidInput(format!(
            "security.violation_tolerance_pu must be finite and >= 0, got {}",
            security.violation_tolerance_pu
        )));
    }
    if security.embedding == SecurityEmbedding::IterativeScreening
        && security.max_iterations > 0
        && security.max_cuts_per_iteration == 0
    {
        return Err(ScedError::InvalidInput(
            "security.max_cuts_per_iteration must be > 0 when security.max_iterations is nonzero"
                .to_string(),
        ));
    }

    let mut seen_branch_indices = HashSet::new();
    for &branch_idx in &security.contingency_branches {
        if branch_idx >= network.branches.len() {
            return Err(ScedError::InvalidInput(format!(
                "security.contingency_branches references unknown branch index {}",
                branch_idx
            )));
        }
        if !seen_branch_indices.insert(branch_idx) {
            return Err(ScedError::InvalidInput(format!(
                "security.contingency_branches contains duplicate branch index {}",
                branch_idx
            )));
        }
    }

    let mut seen_hvdc_indices = HashSet::new();
    for &hvdc_idx in &security.hvdc_contingency_indices {
        if hvdc_idx >= normalized.input.hvdc_links.len() {
            return Err(ScedError::InvalidInput(format!(
                "security.hvdc_contingency_indices references unknown HVDC link index {}",
                hvdc_idx
            )));
        }
        if !seen_hvdc_indices.insert(hvdc_idx) {
            return Err(ScedError::InvalidInput(format!(
                "security.hvdc_contingency_indices contains duplicate HVDC link index {}",
                hvdc_idx
            )));
        }
    }

    Ok(())
}

fn validate_commitment_vector_length(
    context: &str,
    values: &[bool],
    expected_len: usize,
) -> Result<(), ScedError> {
    if values.len() != expected_len {
        return Err(ScedError::InvalidInput(format!(
            "{context} length {} does not match in-service generator count {}",
            values.len(),
            expected_len
        )));
    }
    Ok(())
}

fn validate_commitment_option_length<T>(
    context: &str,
    values: &[T],
    expected_len: usize,
) -> Result<(), ScedError> {
    if values.len() != expected_len {
        return Err(ScedError::InvalidInput(format!(
            "{context} length {} does not match in-service generator count {}",
            values.len(),
            expected_len
        )));
    }
    Ok(())
}

fn validate_sparse_mask_length(
    context: &str,
    mask: Option<&[bool]>,
    expected_len: usize,
) -> Result<(), ScedError> {
    if let Some(mask) = mask
        && mask.len() != expected_len
    {
        return Err(ScedError::InvalidInput(format!(
            "{context} mask length {} does not match in-service generator count {}",
            mask.len(),
            expected_len
        )));
    }
    Ok(())
}

fn validate_storage_commitment_mask(
    context: &str,
    schedule: &[bool],
    network: &Network,
    in_service_gen_indices: &[usize],
) -> Result<(), ScedError> {
    for (local_idx, &network_gen_idx) in in_service_gen_indices.iter().enumerate() {
        if network.generators[network_gen_idx].is_storage() && !schedule[local_idx] {
            return Err(ScedError::InvalidInput(format!(
                "{context} cannot turn storage generator {} off; storage units are continuously dispatchable in the dispatch model",
                local_idx
            )));
        }
    }
    Ok(())
}

fn validate_commitment_options(
    options: &IndexedCommitmentOptions,
    expected_len: usize,
) -> Result<(), ScedError> {
    if let Some(initial_commitment) = options.initial_commitment.as_deref() {
        validate_commitment_vector_length("initial_commitment", initial_commitment, expected_len)?;
    }
    validate_sparse_mask_length(
        "initial_commitment",
        options.initial_commitment_mask.as_deref(),
        expected_len,
    )?;
    if let Some(initial_hours_on) = options.initial_hours_on.as_deref() {
        validate_commitment_option_length("initial_hours_on", initial_hours_on, expected_len)?;
    }
    validate_sparse_mask_length(
        "initial_hours_on",
        options.initial_hours_on_mask.as_deref(),
        expected_len,
    )?;
    if let Some(initial_offline_hours) = options.initial_offline_hours.as_deref() {
        validate_commitment_option_length(
            "initial_offline_hours",
            initial_offline_hours,
            expected_len,
        )?;
    }
    validate_sparse_mask_length(
        "initial_offline_hours",
        options.initial_offline_hours_mask.as_deref(),
        expected_len,
    )?;
    if let Some(initial_starts_24h) = options.initial_starts_24h.as_deref() {
        validate_commitment_option_length("initial_starts_24h", initial_starts_24h, expected_len)?;
    }
    validate_sparse_mask_length(
        "initial_starts_24h",
        options.initial_starts_24h_mask.as_deref(),
        expected_len,
    )?;
    if let Some(initial_starts_168h) = options.initial_starts_168h.as_deref() {
        validate_commitment_option_length(
            "initial_starts_168h",
            initial_starts_168h,
            expected_len,
        )?;
    }
    validate_sparse_mask_length(
        "initial_starts_168h",
        options.initial_starts_168h_mask.as_deref(),
        expected_len,
    )?;
    if let Some(initial_energy_mwh_24h) = options.initial_energy_mwh_24h.as_deref() {
        validate_commitment_option_length(
            "initial_energy_mwh_24h",
            initial_energy_mwh_24h,
            expected_len,
        )?;
    }
    validate_sparse_mask_length(
        "initial_energy_mwh_24h",
        options.initial_energy_mwh_24h_mask.as_deref(),
        expected_len,
    )?;
    Ok(())
}

fn validate_commitment_inputs(
    network: &Network,
    commitment: &CommitmentMode,
    n_periods: usize,
    in_service_gen_indices: &[usize],
) -> Result<(), ScedError> {
    let n_in_service_gens = in_service_gen_indices.len();
    match commitment {
        CommitmentMode::AllCommitted => Ok(()),
        CommitmentMode::Fixed {
            commitment,
            per_period,
        } => {
            validate_commitment_vector_length(
                "fixed commitment schedule",
                commitment,
                n_in_service_gens,
            )?;
            validate_storage_commitment_mask(
                "fixed commitment schedule",
                commitment,
                network,
                in_service_gen_indices,
            )?;
            if let Some(per_period) = per_period {
                if per_period.len() != n_periods {
                    return Err(ScedError::InvalidInput(format!(
                        "fixed per_period commitment length {} does not match n_periods {}",
                        per_period.len(),
                        n_periods
                    )));
                }
                for (period, schedule) in per_period.iter().enumerate() {
                    validate_commitment_vector_length(
                        &format!("fixed commitment schedule for period {}", period),
                        schedule,
                        n_in_service_gens,
                    )?;
                    validate_storage_commitment_mask(
                        &format!("fixed commitment schedule for period {}", period),
                        schedule,
                        network,
                        in_service_gen_indices,
                    )?;
                }
            }
            Ok(())
        }
        CommitmentMode::Optimize(options) => {
            validate_commitment_options(options, n_in_service_gens)
        }
        CommitmentMode::Additional {
            da_commitment,
            options,
        } => {
            if da_commitment.len() != n_periods {
                return Err(ScedError::InvalidInput(format!(
                    "additional commitment schedule length {} does not match n_periods {}",
                    da_commitment.len(),
                    n_periods
                )));
            }
            for (period, schedule) in da_commitment.iter().enumerate() {
                validate_commitment_vector_length(
                    &format!("additional commitment schedule for period {}", period),
                    schedule,
                    n_in_service_gens,
                )?;
            }
            validate_commitment_options(options, n_in_service_gens)
        }
    }
}

fn validate_commitment_constraints(
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
) -> Result<(), ScedError> {
    for constraint in problem_spec.commitment_constraints {
        if constraint.period_idx >= problem_spec.n_periods {
            return Err(ScedError::InvalidInput(format!(
                "commitment constraint {} references period {} outside n_periods {}",
                constraint.name, constraint.period_idx, problem_spec.n_periods
            )));
        }
        for term in &constraint.terms {
            if term.gen_index >= n_in_service_gens {
                return Err(ScedError::InvalidInput(format!(
                    "commitment constraint {} references generator {} outside in-service generator count {}",
                    constraint.name, term.gen_index, n_in_service_gens
                )));
            }
        }
    }
    Ok(())
}

fn validate_startup_window_limits(
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
) -> Result<(), ScedError> {
    for limit in problem_spec.startup_window_limits {
        if limit.gen_index >= n_in_service_gens {
            return Err(ScedError::InvalidInput(format!(
                "startup_window_limit references generator {} outside in-service generator count {}",
                limit.gen_index, n_in_service_gens
            )));
        }
        if limit.start_period_idx > limit.end_period_idx {
            return Err(ScedError::InvalidInput(format!(
                "startup_window_limit for generator {} has start_period_idx {} after end_period_idx {}",
                limit.gen_index, limit.start_period_idx, limit.end_period_idx
            )));
        }
        if limit.end_period_idx >= problem_spec.n_periods {
            return Err(ScedError::InvalidInput(format!(
                "startup_window_limit for generator {} references end period {} outside n_periods {}",
                limit.gen_index, limit.end_period_idx, problem_spec.n_periods
            )));
        }
    }
    Ok(())
}

fn validate_peak_demand_charges(
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
) -> Result<(), ScedError> {
    for charge in problem_spec.peak_demand_charges {
        if charge.gen_index >= n_in_service_gens {
            return Err(ScedError::InvalidInput(format!(
                "peak_demand_charge {:?} references generator {} outside in-service generator count {}",
                charge.name, charge.gen_index, n_in_service_gens
            )));
        }
        if charge.period_indices.is_empty() {
            return Err(ScedError::InvalidInput(format!(
                "peak_demand_charge {:?} has empty period_indices",
                charge.name
            )));
        }
        for &period in &charge.period_indices {
            if period >= problem_spec.n_periods {
                return Err(ScedError::InvalidInput(format!(
                    "peak_demand_charge {:?} references period {} outside n_periods {}",
                    charge.name, period, problem_spec.n_periods
                )));
            }
        }
        if !charge.charge_per_mw.is_finite() {
            return Err(ScedError::InvalidInput(format!(
                "peak_demand_charge {:?} has non-finite charge_per_mw {}",
                charge.name, charge.charge_per_mw
            )));
        }
    }
    Ok(())
}

fn validate_energy_window_limits(
    problem_spec: &DispatchProblemSpec<'_>,
    n_in_service_gens: usize,
) -> Result<(), ScedError> {
    for limit in problem_spec.energy_window_limits {
        if limit.gen_index >= n_in_service_gens {
            return Err(ScedError::InvalidInput(format!(
                "energy_window_limit references generator {} outside in-service generator count {}",
                limit.gen_index, n_in_service_gens
            )));
        }
        if limit.start_period_idx > limit.end_period_idx {
            return Err(ScedError::InvalidInput(format!(
                "energy_window_limit for generator {} has start_period_idx {} after end_period_idx {}",
                limit.gen_index, limit.start_period_idx, limit.end_period_idx
            )));
        }
        if limit.end_period_idx >= problem_spec.n_periods {
            return Err(ScedError::InvalidInput(format!(
                "energy_window_limit for generator {} references end period {} outside n_periods {}",
                limit.gen_index, limit.end_period_idx, problem_spec.n_periods
            )));
        }
        if limit.min_energy_mwh.is_none() && limit.max_energy_mwh.is_none() {
            return Err(ScedError::InvalidInput(format!(
                "energy_window_limit for generator {} must specify at least one bound",
                limit.gen_index
            )));
        }
        if let (Some(min_energy), Some(max_energy)) = (limit.min_energy_mwh, limit.max_energy_mwh)
            && min_energy > max_energy + 1e-9
        {
            return Err(ScedError::InvalidInput(format!(
                "energy_window_limit for generator {} has min_energy_mwh {} above max_energy_mwh {}",
                limit.gen_index, min_energy, max_energy
            )));
        }
    }
    Ok(())
}

fn validate_storage_inputs(
    network: &Network,
    problem_spec: &DispatchProblemSpec<'_>,
) -> Result<(), ScedError> {
    for curve in problem_spec.ph_head_curves {
        let Some(generator) = network.generators.get(curve.gen_index) else {
            return Err(ScedError::InvalidInput(format!(
                "ph_head_curves references unknown generator index {}",
                curve.gen_index
            )));
        };
        if !generator.is_storage() {
            return Err(ScedError::InvalidInput(format!(
                "ph_head_curves generator index {} is not a storage unit",
                curve.gen_index
            )));
        }
        if curve.breakpoints.len() < 2 {
            return Err(ScedError::InvalidInput(format!(
                "ph_head_curves for generator index {} requires at least two breakpoints",
                curve.gen_index
            )));
        }
        let mut prev_soc = None::<f64>;
        let mut prev_slope = None::<f64>;
        let mut prev_pmax = None::<f64>;
        for (point_idx, &(soc_mwh, pmax_mw)) in curve.breakpoints.iter().enumerate() {
            if !(soc_mwh.is_finite() && pmax_mw.is_finite()) {
                return Err(ScedError::InvalidInput(format!(
                    "ph_head_curves[gen_index={}].breakpoints[{point_idx}] must be finite",
                    curve.gen_index
                )));
            }
            if pmax_mw < 0.0 {
                return Err(ScedError::InvalidInput(format!(
                    "ph_head_curves[gen_index={}].breakpoints[{point_idx}] has negative pmax_mw {}",
                    curve.gen_index, pmax_mw
                )));
            }
            if let Some(prev_soc_val) = prev_soc
                && soc_mwh <= prev_soc_val
            {
                return Err(ScedError::InvalidInput(format!(
                    "ph_head_curves for generator index {} must have strictly increasing soc_mwh breakpoints",
                    curve.gen_index
                )));
            }
            if let Some(prev_pmax_val) = prev_pmax
                && pmax_mw + 1e-9 < prev_pmax_val
            {
                return Err(ScedError::InvalidInput(format!(
                    "ph_head_curves for generator index {} must be nondecreasing in pmax_mw",
                    curve.gen_index
                )));
            }
            if point_idx > 0 {
                let (prev_soc_val, prev_pmax_val) = curve.breakpoints[point_idx - 1];
                let slope = (pmax_mw - prev_pmax_val) / (soc_mwh - prev_soc_val);
                if let Some(prev_slope_val) = prev_slope
                    && slope > prev_slope_val + 1e-9
                {
                    return Err(ScedError::InvalidInput(format!(
                        "ph_head_curves for generator index {} must be concave",
                        curve.gen_index
                    )));
                }
                prev_slope = Some(slope);
            }
            prev_soc = Some(soc_mwh);
            prev_pmax = Some(pmax_mw);
        }
    }
    for constraint in problem_spec.ph_mode_constraints {
        let Some(generator) = network.generators.get(constraint.gen_index) else {
            return Err(ScedError::InvalidInput(format!(
                "ph_mode_constraints references unknown generator index {}",
                constraint.gen_index
            )));
        };
        if !generator.is_storage() {
            return Err(ScedError::InvalidInput(format!(
                "ph_mode_constraints generator index {} is not a storage unit",
                constraint.gen_index
            )));
        }
    }

    if let Some(storage_self_schedules) = problem_spec.storage_self_schedules {
        for (&gen_index, periods) in storage_self_schedules {
            let Some(generator) = network.generators.get(gen_index) else {
                return Err(ScedError::InvalidInput(format!(
                    "storage_self_schedules references unknown generator index {}",
                    gen_index
                )));
            };
            if !generator.is_storage() {
                return Err(ScedError::InvalidInput(format!(
                    "storage_self_schedules generator index {} is not a storage unit",
                    gen_index
                )));
            }
            validate_exact_length(
                &format!("storage_self_schedules[{gen_index}]"),
                periods.len(),
                problem_spec.n_periods,
            )?;
            for (period, &value_mw) in periods.iter().enumerate() {
                if !value_mw.is_finite() {
                    return Err(ScedError::InvalidInput(format!(
                        "storage_self_schedules[{gen_index}][{period}] must be finite"
                    )));
                }
            }
        }
    }

    let reserve_product_ids: std::collections::HashSet<&str> = problem_spec
        .reserve_products
        .iter()
        .map(|product| product.id.as_str())
        .collect();
    for (&gen_index, products) in problem_spec.storage_reserve_soc_impact {
        let Some(generator) = network.generators.get(gen_index) else {
            return Err(ScedError::InvalidInput(format!(
                "storage_reserve_soc_impact references unknown generator index {}",
                gen_index
            )));
        };
        if !generator.is_storage() {
            return Err(ScedError::InvalidInput(format!(
                "storage_reserve_soc_impact generator index {} is not a storage unit",
                gen_index
            )));
        }
        for (product_id, periods) in products {
            if !reserve_product_ids.contains(product_id.as_str()) {
                return Err(ScedError::InvalidInput(format!(
                    "storage_reserve_soc_impact for generator {} references unknown reserve product_id {}",
                    gen_index, product_id
                )));
            }
            validate_exact_length(
                &format!("storage_reserve_soc_impact[{gen_index}][{product_id}]"),
                periods.len(),
                problem_spec.n_periods,
            )?;
            for (period, &impact) in periods.iter().enumerate() {
                if !impact.is_finite() {
                    return Err(ScedError::InvalidInput(format!(
                        "storage_reserve_soc_impact[{gen_index}][{product_id}][{period}] must be finite"
                    )));
                }
            }
        }
    }
    Ok(())
}
