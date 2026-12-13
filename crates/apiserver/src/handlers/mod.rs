pub mod aggregation;
pub mod apiregistration_validation;
#[cfg(test)]
mod apiregistration_validation_tests;
pub mod approval;
pub mod authorization;
pub mod cel_cost;
pub mod cel_regex;
pub mod cel_rules;
pub mod certificates;
pub mod core;
pub mod cr;
pub mod crd;
#[cfg(test)]
mod crd_pattern_cost;
#[cfg(test)]
mod crd_pattern_parity;
#[cfg(test)]
mod crd_schema_parity;
pub mod csr;
pub mod defaults;
#[cfg(test)]
mod delete_preconditions_tests;
pub mod device_taint_rule;
pub mod discovery;
#[cfg(test)]
mod exclude_resource_rules_tests;
pub mod field_selector;
#[cfg(test)]
mod field_selector_tests;
pub mod flowcontrol_validation;
#[cfg(test)]
mod flowcontrol_validation_tests;
pub mod generic;
#[cfg(test)]
mod hub_admission_tests;
#[cfg(test)]
mod hub_read_tests;
#[cfg(test)]
mod hub_write_tests;
pub mod job_validation;
#[cfg(test)]
mod job_validation_tests;
pub mod json_patch;
pub(crate) mod jsonpath;
#[cfg(test)]
mod list_budget_tests;
pub(crate) mod list_items;
#[cfg(test)]
mod list_pagination_tests;
pub mod metrics;
pub mod namespaces;
pub mod networking_validation;
mod networking_validation_format;
#[cfg(test)]
mod networking_validation_tests;
#[cfg(test)]
mod no_null_fields_tests;
#[cfg(test)]
mod object_meta_write_tests;
pub mod oidc;
pub mod pod_validation;
#[cfg(test)]
mod pod_validation_tests;
pub mod pods;
#[cfg(test)]
mod pods_list_tests;
#[cfg(test)]
mod pom_coverage_tests;
pub mod proxy;
#[cfg(test)]
mod put_server_owned_metadata_tests;
#[cfg(test)]
mod pvc_quota_tests;
#[cfg(test)]
mod request_meta_cas_tests;
pub mod resource;
#[cfg(test)]
mod resource_quota_scopes_tests;
pub mod scale;
#[cfg(test)]
mod server_owned_metadata_admission_tests;
#[cfg(test)]
mod service_status_tests;
#[cfg(test)]
mod stack_budget_tests;
pub mod status;
mod status_validation;
#[cfg(test)]
mod status_validation_kind_tests;
#[cfg(test)]
mod status_validation_tests;
pub mod storage_validation;
mod storage_validation_sources;
#[cfg(test)]
mod storage_validation_tests;
pub mod storage_versions;
pub mod storagemigration;
pub mod stream;
#[cfg(test)]
mod subresource_admission_tests;
pub mod table;
#[cfg(test)]
pub(crate) mod test_support;
pub mod tokens;
pub mod watch;
#[cfg(test)]
mod webhook_client_config_tests;
#[cfg(test)]
mod write_race_tests;
