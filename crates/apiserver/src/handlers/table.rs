use crate::handlers::crd::CustomResourceColumnDefinition;
use crate::types::ObjectMeta;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn wants_table(accept: &str) -> bool {
    accept.contains("as=Table")
}

/// Extract the Table version from an Accept header, e.g.
/// `application/json;as=Table;g=meta.k8s.io;v=v1beta1,application/json` → `Some("v1beta1")`.
/// Returns None when no Table preference is present.
///
/// Only the first `as=Table` media-type in the header is inspected (clients list
/// preferences in priority order; the first match is authoritative).
pub fn table_accept_version(accept: &str) -> Option<&str> {
    for part in accept.split(',') {
        let part = part.trim();
        if !part.contains("as=Table") {
            continue;
        }
        for param in part.split(';') {
            let param = param.trim();
            if let Some(version) = param.strip_prefix("v=") {
                return Some(version);
            }
        }
        // as=Table present but no v= param — treat as v1.
        return Some("v1");
    }
    None
}

/// The Table apiVersions u7s implements. Upstream clients (and the sig-api-machinery
/// conformance suite) still negotiate the long-deprecated `meta.k8s.io/v1beta1` alongside
/// `v1` — both carry an identical field shape, so both are accepted; anything else is 406.
pub fn is_supported_table_version(version: &str) -> bool {
    version == "v1" || version == "v1beta1"
}

/// The `meta.k8s.io/<version>` apiVersion to echo in a Table response, reflecting whichever
/// supported version the client negotiated via Accept's `v=` parameter (defaulting to v1,
/// matching `table_accept_version`'s own default for a versionless `as=Table` request).
pub fn table_api_version(accept: &str) -> String {
    format!(
        "meta.k8s.io/{}",
        table_accept_version(accept).unwrap_or("v1")
    )
}

/// Stamps the negotiated `apiVersion` onto a Table built by `build_table`, and — for LIST
/// calls — the `metadata.resourceVersion`/`metadata.continue` fields upstream's `Table` type
/// carries via an embedded `ListMeta` (same as every List type). The e2e chunking client reads
/// `table.Continue` to fetch the next page and requires `table.ResourceVersion` to be non-empty
/// on every list-shaped Table response.
pub fn finalize_table(
    mut table: serde_json::Value,
    api_version: &str,
    resource_version: Option<&str>,
    continue_token: Option<String>,
) -> serde_json::Value {
    table["apiVersion"] = serde_json::Value::from(api_version);
    if resource_version.is_some() || continue_token.is_some() {
        let mut meta = serde_json::Map::new();
        if let Some(rv) = resource_version {
            meta.insert("resourceVersion".to_string(), serde_json::Value::from(rv));
        }
        if let Some(c) = continue_token {
            meta.insert("continue".to_string(), serde_json::Value::from(c));
        }
        table["metadata"] = serde_json::Value::Object(meta);
    }
    table
}

/// Table for a LIST response.
pub fn build_table(
    group: &str,
    plural: &str,
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    build_table_for(group, plural, objects, false)
}

/// Table for a single-object GET. Upstream prints a lone StorageClass without the `(default)`
/// marker, which only its list printer computes.
pub fn build_object_table(group: &str, plural: &str, obj: serde_json::Value) -> serde_json::Value {
    build_table_for(group, plural, [obj], true)
}

fn build_table_for(
    group: &str,
    plural: &str,
    objects: impl IntoIterator<Item = serde_json::Value>,
    single: bool,
) -> serde_json::Value {
    match (group, plural) {
        ("", "pods") => build_pod_table(objects),
        ("", "nodes") => build_node_table(objects),
        ("apps", "deployments") => build_deployment_table(objects),
        ("", "services") => build_service_table(objects),
        ("apps", "replicasets") => build_replicaset_table(objects),
        ("apps", "statefulsets") => build_statefulset_table(objects),
        ("apps", "daemonsets") => build_daemonset_table(objects),
        ("", "namespaces") => build_namespace_table(objects),
        ("", "configmaps") => build_configmap_table(objects),
        ("scheduling.k8s.io", "priorityclasses") => build_priorityclass_table(objects),
        ("", "secrets") => build_secret_table(objects),
        ("", "serviceaccounts") => build_serviceaccount_table(objects),
        ("batch", "jobs") => build_job_table(objects),
        ("batch", "cronjobs") => build_cronjob_table(objects),
        ("", "persistentvolumeclaims") => build_pvc_table(objects),
        ("", "persistentvolumes") => build_pv_table(objects),
        ("certificates.k8s.io", "certificatesigningrequests") => build_csr_table(objects),
        ("autoscaling", "horizontalpodautoscalers") => build_hpa_table(objects),
        ("apiregistration.k8s.io", "apiservices") => build_apiservice_table(objects),
        _ => build_remaining_table(group, plural, objects, single),
    }
}

const NAME_DOC: &str = "Name must be unique within a namespace. Is required when creating resources, although some resources may allow a client to request the generation of an appropriate name automatically. Name is primarily intended for creation idempotence and configuration definition. Cannot be updated. More info: https://kubernetes.io/docs/concepts/overview/working-with-objects/names#names";
const AGE_DOC: &str = "CreationTimestamp is a timestamp representing the server time when this object was created. It is not guaranteed to be set in happens-before order across separate operations. Clients may not set this value. It is represented in RFC3339 form and is in UTC.";
const CONTAINERS_DOC: &str = "Names of each container in the template.";
const IMAGES_DOC: &str = "Images referenced by each container in the template.";
const PARAM_KIND_DOC: &str =
    "ParamKind specifies the kind of resources used to parameterize this policy";
const POLICY_NAME_DOC: &str =
    "PolicyName indicates the policy definition which the policy binding binded to";
const PARAM_REF_DOC: &str =
    "ParamRef indicates the param resource which sets the configuration param";

fn name_col() -> serde_json::Value {
    col("Name", NAME_DOC, "string")
}

fn age_col() -> serde_json::Value {
    col("Age", AGE_DOC, "string")
}

/// Tables for every built-in kind that has a printer in upstream `printers.go` beyond the
/// hand-written builders above, plus the Name/Age fallback upstream also uses for kinds
/// without one (limitranges, roles, clusterroles).
fn build_remaining_table(
    group: &str,
    plural: &str,
    objects: impl IntoIterator<Item = serde_json::Value>,
    single: bool,
) -> serde_json::Value {
    let cols = |extra: Vec<serde_json::Value>| {
        let mut all = vec![name_col()];
        all.extend(extra);
        all
    };
    let with_age = |mut extra: Vec<serde_json::Value>| {
        extra.push(age_col());
        cols(extra)
    };
    let s = "string";
    match (group, plural) {
        ("", "podtemplates") => kind_table(
            cols(vec![
                col("Containers", CONTAINERS_DOC, s),
                col("Images", IMAGES_DOC, s),
                col("Pod Labels", "The labels for the pod template.", s),
            ]),
            "PodTemplate",
            objects,
            podtemplate_row,
        ),
        ("policy", "poddisruptionbudgets") => kind_table(
            with_age(vec![
                col(
                    "Min Available",
                    "The minimum number of pods that must be available.",
                    s,
                ),
                col(
                    "Max Unavailable",
                    "The maximum number of pods that may be unavailable.",
                    s,
                ),
                col(
                    "Allowed Disruptions",
                    "Calculated number of pods that may be disrupted at this time.",
                    "integer",
                ),
            ]),
            "PodDisruptionBudget",
            objects,
            pdb_row,
        ),
        ("", "replicationcontrollers") => kind_table(
            with_age(vec![
                col("Desired", "Replicas is the number of desired replicas. This is a pointer to distinguish between explicit zero and unspecified. Defaults to 1. More info: https://kubernetes.io/docs/concepts/workloads/controllers/replicationcontroller#what-is-a-replicationcontroller", "integer"),
                col("Current", "Replicas is the most recently observed number of replicas. More info: https://kubernetes.io/docs/concepts/workloads/controllers/replicationcontroller#what-is-a-replicationcontroller", "integer"),
                col("Ready", "The number of ready replicas for this replication controller.", "integer"),
            ])
            .into_iter()
            .chain([
                wide_col("Containers", CONTAINERS_DOC, s),
                wide_col("Images", IMAGES_DOC, s),
                wide_col("Selector", "Selector is a label query over pods that should match the Replicas count. If Selector is empty, it is defaulted to the labels present on the Pod template. Label keys and values that must match in order to be controlled by this replication controller, if empty defaulted to labels on Pod template. More info: https://kubernetes.io/docs/concepts/overview/working-with-objects/labels/#label-selectors", s),
            ])
            .collect(),
            "ReplicationController",
            objects,
            replicationcontroller_row,
        ),
        ("", "endpoints") => kind_table(
            with_age(vec![col("Endpoints", "The set of all endpoints is the union of all subsets. Addresses are placed into subsets according to the IPs they share. A single address with multiple ports, some of which are ready and some of which are not (because they come from different containers) will result in the address being displayed in different subsets for the different ports. No address will appear in both Addresses and NotReadyAddresses in the same subset. Sets of addresses and ports that comprise a service.", s)]),
            "Endpoints",
            objects,
            endpoints_row,
        ),
        ("", "events") | ("events.k8s.io", "events") => kind_table(
            vec![
                col("Last Seen", "The time at which the most recent occurrence of this event was recorded.", s),
                col("Type", "Type of this event (Normal, Warning), new types could be added in the future", s),
                col("Reason", "This should be a short, machine understandable string that gives the reason for the transition into the object's current status.", s),
                col("Object", "The object that this event is about.", s),
                wide_col("Subobject", "If referring to a piece of an object instead of an entire object, this string should contain a valid JSON/Go field access statement, such as desiredState.manifest.containers[2]. For example, if the object reference is to a container within a pod, this would take on a value like: \"spec.containers{name}\" (where \"name\" refers to the name of the container that triggered the event) or if no container name is specified \"spec.containers[2]\" (container with index 2 in this pod). This syntax is chosen only to have some well-defined way of referencing a part of an object.", s),
                wide_col("Source", "The component reporting this event. Should be a short machine understandable string.", s),
                col("Message", "A human-readable description of the status of this operation.", s),
                wide_col("First Seen", "The time at which the event was first recorded. (Time of server receipt is in TypeMeta.)", s),
                wide_col("Count", "The number of times this event has occurred.", s),
                wide_col("Name", NAME_DOC, s),
            ],
            "Event",
            objects,
            event_row,
        ),
        ("", "resourcequotas") => kind_table(
            with_age(vec![
                col(
                    "Request",
                    "Request represents a minimum amount of cpu/memory that a container may consume.",
                    s,
                ),
                col(
                    "Limit",
                    "Limits control the maximum amount of cpu/memory that a container may use independent of contention on the node.",
                    s,
                ),
            ]),
            "ResourceQuota",
            objects,
            resourcequota_row,
        ),
        ("apps", "controllerrevisions") => kind_table(
            with_age(vec![
                col("Controller", "Controller of the object", s),
                col("Revision", "Revision indicates the revision of the state represented by Data.", s),
            ]),
            "ControllerRevision",
            objects,
            controllerrevision_row,
        ),
        ("networking.k8s.io", "ingresses") => kind_table(
            with_age(vec![
                col(
                    "Class",
                    "The name of the IngressClass resource that should be used for additional configuration",
                    s,
                ),
                col(
                    "Hosts",
                    "Hosts that incoming requests are matched against before the ingress rule",
                    s,
                ),
                col(
                    "Address",
                    "Address is a list containing ingress points for the load-balancer",
                    s,
                ),
                col("Ports", "Ports of TLS configurations that open", s),
            ]),
            "Ingress",
            objects,
            ingress_row,
        ),
        ("networking.k8s.io", "ingressclasses") => kind_table(
            with_age(vec![
                col(
                    "Controller",
                    "Controller that is responsible for handling this class",
                    s,
                ),
                col(
                    "Parameters",
                    "A reference to a resource with additional parameters",
                    s,
                ),
            ]),
            "IngressClass",
            objects,
            ingressclass_row,
        ),
        ("networking.k8s.io", "networkpolicies") => kind_table(
            with_age(vec![col(
                "Pod-Selector",
                "podSelector selects the pods to which this NetworkPolicy object applies. The array of rules is applied to any pods selected by this field. An empty selector matches all pods in the policy's namespace. Multiple network policies can select the same set of pods. In this case, the ingress rules for each are combined additively. This field is optional. If it is not specified, it defaults to an empty selector.",
                s,
            )]),
            "NetworkPolicy",
            objects,
            networkpolicy_row,
        ),
        ("networking.k8s.io", "servicecidrs") => kind_table(
            with_age(vec![col(
                "CIDRs",
                "cidrs defines the IP blocks in CIDR notation (e.g. \"192.168.0.0/24\" or \"2001:db8::/64\") from which to assign service cluster IPs. Max of two CIDRs is allowed, one of each IP family. This field is immutable.",
                s,
            )]),
            "ServiceCIDR",
            objects,
            servicecidr_row,
        ),
        ("networking.k8s.io", "ipaddresses") => kind_table(
            cols(vec![col(
                "ParentRef",
                "parentRef references the resource that an IPAddress is attached to. An IPAddress must reference a parent object.",
                s,
            )]),
            "IPAddress",
            objects,
            ipaddress_row,
        ),
        ("discovery.k8s.io", "endpointslices") => kind_table(
            with_age(vec![
                col(
                    "AddressType",
                    "addressType specifies the type of address carried by this EndpointSlice. All addresses in this slice must be the same type. This field is immutable after creation. The following address types are currently supported: * IPv4: Represents an IPv4 Address. * IPv6: Represents an IPv6 Address. * FQDN: Represents a Fully Qualified Domain Name. (Deprecated) The EndpointSlice controller only generates, and kube-proxy only processes, slices of addressType \"IPv4\" and \"IPv6\". No semantics are defined for the \"FQDN\" type.",
                    s,
                ),
                col("Ports", "ports specifies the list of network ports exposed by each endpoint in this slice. Each port must have a unique name. Each slice may include a maximum of 100 ports. Services always have at least 1 port, so EndpointSlices generated by the EndpointSlice controller will likewise always have at least 1 port. EndpointSlices used for other purposes may have an empty ports list.", s),
                col("Endpoints", "endpoints is a list of unique endpoints in this slice. Each slice may include a maximum of 1000 endpoints.", s),
            ]),
            "EndpointSlice",
            objects,
            endpointslice_row,
        ),
        ("rbac.authorization.k8s.io", "rolebindings" | "clusterrolebindings") => {
            let (kind, role_doc, noun) = if plural == "rolebindings" {
                ("RoleBinding", "roleRef can reference a Role in the current namespace or a ClusterRole in the global namespace. If the RoleRef cannot be resolved, the Authorizer must return an error.", "roleBinding")
            } else {
                ("ClusterRoleBinding", "roleRef can only reference a ClusterRole in the global namespace. If the RoleRef cannot be resolved, the Authorizer must return an error.", "clusterRoleBinding")
            };
            kind_table(
                cols(vec![
                    col("Role", role_doc, s),
                    age_col(),
                    wide_col("Users", &format!("Users in the {noun}"), s),
                    wide_col("Groups", &format!("Groups in the {noun}"), s),
                    wide_col("ServiceAccounts", &format!("ServiceAccounts in the {noun}"), s),
                ]),
                kind,
                objects,
                rolebinding_row,
            )
        }
        ("storage.k8s.io", "storageclasses") => {
            let objects: Vec<serde_json::Value> = objects.into_iter().collect();
            let default = if single {
                None
            } else {
                effective_default_storage_class(&objects)
            };
            kind_table(
                with_age(vec![
                    col("Provisioner", "provisioner indicates the type of the provisioner.", s),
                    col("ReclaimPolicy", "reclaimPolicy controls the reclaimPolicy for dynamically provisioned PersistentVolumes of this storage class. Defaults to Delete.", s),
                    col("VolumeBindingMode", "volumeBindingMode indicates how PersistentVolumeClaims should be provisioned and bound.  When unset, VolumeBindingImmediate is used. This field is only honored by servers that enable the VolumeScheduling feature.", s),
                    col("AllowVolumeExpansion", "allowVolumeExpansion shows whether the storage class allow volume expand.", s),
                ]),
                "StorageClass",
                objects,
                |obj| storageclass_row(obj, default.as_deref()),
            )
        }
        ("storage.k8s.io", "volumeattributesclasses") => kind_table(
            with_age(vec![col(
                "DriverName",
                "Name of the CSI driver. This field is immutable.",
                s,
            )]),
            "VolumeAttributesClass",
            objects,
            volumeattributesclass_row,
        ),
        ("storage.k8s.io", "volumeattachments") => kind_table(
            vec![
                name_col(),
                name_format_col(
                    "Attacher",
                    "attacher indicates the name of the volume driver that MUST handle this request.",
                    s,
                ),
                col("PV", "persistentVolumeName represents the name of the persistent volume to attach.", s),
                col("Node", "nodeName represents the node that the volume should be attached to.", s),
                col("Attached", "attached indicates the volume is successfully attached.", "boolean"),
                age_col(),
            ],
            "VolumeAttachment",
            objects,
            volumeattachment_row,
        ),
        ("storage.k8s.io", "csinodes") => kind_table(
            with_age(vec![col(
                "Drivers",
                "Drivers indicates the number of CSI drivers registered on the node",
                "integer",
            )]),
            "CSINode",
            objects,
            csinode_row,
        ),
        ("storage.k8s.io", "csidrivers") => kind_table(
            with_age(vec![
                col("AttachRequired", "attachRequired indicates this CSI volume driver requires an attach operation.", "boolean"),
                col("PodInfoOnMount", "podInfoOnMount indicates this CSI volume driver requires additional pod information during mount operations.", "boolean"),
                col("StorageCapacity", "storageCapacity indicates that the CSI volume driver wants pod scheduling to consider the storage capacity.", "boolean"),
                col("TokenRequests", "tokenRequests indicates the CSI driver needs pods' service account tokens it is mounting volume for.", s),
                col("RequiresRepublish", "requiresRepublish indicates the CSI driver wants NodePublishVolume being periodically called.", "boolean"),
                col("Modes", "volumeLifecycleModes defines what kind of volumes this CSI volume driver supports.", s),
            ]),
            "CSIDriver",
            objects,
            csidriver_row,
        ),
        ("storage.k8s.io", "csistoragecapacities") => kind_table(
            cols(vec![
                col("StorageClassName", "storageClassName represents the name of the StorageClass that the reported capacity applies to.", s),
                col("Capacity", "capacity is the value reported by the CSI driver in its GetCapacityResponse.", s),
            ]),
            "CSIStorageCapacity",
            objects,
            csistoragecapacity_row,
        ),
        ("node.k8s.io", "runtimeclasses") => kind_table(
            with_age(vec![col(
                "Handler",
                "handler specifies the underlying runtime and configuration that the CRI implementation will use to handle pods of this class.",
                s,
            )]),
            "RuntimeClass",
            objects,
            runtimeclass_row,
        ),
        ("coordination.k8s.io", "leases") => kind_table(
            with_age(vec![col(
                "Holder",
                "holderIdentity contains the identity of the holder of a current lease.",
                s,
            )]),
            "Lease",
            objects,
            lease_row,
        ),
        ("coordination.k8s.io", "leasecandidates") => kind_table(
            with_age(vec![
                col("LeaseName", "LeaseName is the name of the lease for which this candidate is contending.", s),
                col("BinaryVersion", "BinaryVersion is the binary version of the candidate.", s),
                col("EmulationVersion", "EmulationVersion is the emulation version of the candidate.", s),
            ]),
            "LeaseCandidate",
            objects,
            leasecandidate_row,
        ),
        ("flowcontrol.apiserver.k8s.io", "flowschemas") => {
            let mut objects: Vec<serde_json::Value> = objects.into_iter().collect();
            objects.sort_by(|a, b| {
                let precedence = |o: &serde_json::Value| o["spec"]["matchingPrecedence"].as_i64();
                precedence(a)
                    .cmp(&precedence(b))
                    .then_with(|| a["metadata"]["name"].as_str().cmp(&b["metadata"]["name"].as_str()))
            });
            kind_table(
                cols(vec![
                    col("PriorityLevel", "`name` is the name of the priority level configuration being referenced.", s),
                    col("MatchingPrecedence", "`matchingPrecedence` is used to choose among the FlowSchemas that match a given request.", s),
                    col("DistinguisherMethod", "`distinguisherMethod` defines how to compute the flow distinguisher for requests that match this schema.", s),
                    age_col(),
                    col("MissingPL", "references a broken or non-existent PriorityLevelConfiguration", s),
                ]),
                "FlowSchema",
                objects,
                flowschema_row,
            )
        }
        ("flowcontrol.apiserver.k8s.io", "prioritylevelconfigurations") => kind_table(
            with_age(vec![
                col("Type", "`type` indicates whether this priority level is subject to limitation on request execution.", s),
                col("NominalConcurrencyShares", "`nominalConcurrencyShares` (NCS) contributes to the computation of the NominalConcurrencyLimit (NominalCL) of this level.", s),
                col("Queues", "`queues` is the number of queues for this priority level.", s),
                col("HandSize", "`handSize` is a small positive number that configures the shuffle sharding of requests into queues.", s),
                col("QueueLengthLimit", "`queueLengthLimit` is the maximum number of requests allowed to be waiting in a given queue of this priority level at a time.", s),
            ]),
            "PriorityLevelConfiguration",
            objects,
            prioritylevel_row,
        ),
        ("admissionregistration.k8s.io", "mutatingwebhookconfigurations" | "validatingwebhookconfigurations") => kind_table(
            with_age(vec![col(
                "Webhooks",
                "Webhooks indicates the number of webhooks registered in this configuration",
                "integer",
            )]),
            if plural == "mutatingwebhookconfigurations" {
                "MutatingWebhookConfiguration"
            } else {
                "ValidatingWebhookConfiguration"
            },
            objects,
            webhook_configuration_row,
        ),
        ("admissionregistration.k8s.io", "validatingadmissionpolicies" | "mutatingadmissionpolicies") => {
            let validating = plural == "validatingadmissionpolicies";
            kind_table(
                with_age(vec![
                    col(
                        if validating { "Validations" } else { "Mutations" },
                        if validating {
                            "Validations indicates the number of validation rules defined in this configuration"
                        } else {
                            "Mutation indicates the number of mutations rules defined in this configuration"
                        },
                        "integer",
                    ),
                    col("ParamKind", PARAM_KIND_DOC, s),
                ]),
                if validating { "ValidatingAdmissionPolicy" } else { "MutatingAdmissionPolicy" },
                objects,
                move |obj| admissionpolicy_row(obj, if validating { "validations" } else { "mutations" }),
            )
        }
        ("admissionregistration.k8s.io", "validatingadmissionpolicybindings" | "mutatingadmissionpolicybindings") => kind_table(
            with_age(vec![
                col("PolicyName", POLICY_NAME_DOC, s),
                col("ParamRef", PARAM_REF_DOC, s),
            ]),
            if plural == "validatingadmissionpolicybindings" {
                "ValidatingAdmissionPolicyBinding"
            } else {
                "MutatingAdmissionPolicyBinding"
            },
            objects,
            admissionpolicybinding_row,
        ),
        ("certificates.k8s.io", "clustertrustbundles") => kind_table(
            cols(vec![col(
                "SignerName",
                "signerName indicates the associated signer, if any.",
                s,
            )]),
            "ClusterTrustBundle",
            objects,
            clustertrustbundle_row,
        ),
        ("certificates.k8s.io", "podcertificaterequests") => kind_table(
            cols(vec![
                col("PodName", "podName is the name of the pod into which the certificate will be mounted.", s),
                col("ServiceAccountName", "serviceAccountName is the name of the service account the pod is running as.", s),
                col("NodeName", "nodeName is the name of the node the pod is assigned to.", s),
                col("SignerName", "signerName indicates the requested signer.", s),
                col("State", "Is the request Pending, Issued, Denied, or Failed?", s),
                col("UnverifiedUserAnnotations", "unverifiedUserAnnotations allows pod authors to pass additional information to the signer implementation.", s),
            ]),
            "PodCertificateRequest",
            objects,
            podcertificaterequest_row,
        ),
        ("resource.k8s.io", "deviceclasses" | "resourceclaimtemplates") => kind_table(
            with_age(vec![]),
            if plural == "deviceclasses" { "DeviceClass" } else { "ResourceClaimTemplate" },
            objects,
            name_age_row,
        ),
        ("resource.k8s.io", "resourceclaims") => kind_table(
            with_age(vec![col(
                "State",
                "A summary of the current state (allocated, pending, reserved, etc.).",
                s,
            )]),
            "ResourceClaim",
            objects,
            resourceclaim_row,
        ),
        ("resource.k8s.io", "resourceslices") => kind_table(
            with_age(vec![
                col("Node", "nodeName identifies the node which provides the resources in this pool.", s),
                col("Driver", "driver identifies the DRA driver providing the capacity information.", s),
                col("Pool", "Name is used as part of the pool name.", s),
            ]),
            "ResourceSlice",
            objects,
            resourceslice_row,
        ),
        ("resource.k8s.io", "devicetaintrules") => kind_table(
            cols(vec![
                col("Key", "The taint key to be applied to a device.", s),
                col("Value", "The taint value corresponding to the taint key.", s),
                col("Effect", "The effect of the taint on claims that do not tolerate the taint and through such claims on the pods using them.", s),
                col("TimeAdded", "TimeAdded represents the time at which the taint was added.", s),
                age_col(),
            ]),
            "DeviceTaintRule",
            objects,
            devicetaintrule_row,
        ),
        ("storagemigration.k8s.io", "storageversionmigrations") => kind_table(
            vec![
                plain_col("Name", NAME_DOC, s, 0),
                col("Resource", "GroupResource to migrate", s),
                col("Status", "Status of the migration", s),
            ],
            "StorageVersionMigration",
            objects,
            storageversionmigration_row,
        ),
        _ => build_generic_table(objects),
    }
}

fn plain_col(name: &str, description: &str, typ: &str, priority: i64) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "type": typ,
        "description": description,
        "priority": priority
    })
}

/// A column named `Name` carries `format: "name"` so kubectl renders it as `kind/name` under
/// `-o name`-style output, as every upstream printer that lists the object name does.
fn with_name_format(mut column: serde_json::Value) -> serde_json::Value {
    if column["name"] == "Name" {
        column["format"] = serde_json::Value::from("name");
    }
    column
}

fn col(name: &str, description: &str, typ: &str) -> serde_json::Value {
    with_name_format(plain_col(name, description, typ, 0))
}

fn wide_col(name: &str, description: &str, typ: &str) -> serde_json::Value {
    with_name_format(plain_col(name, description, typ, 1))
}

fn name_format_col(name: &str, description: &str, typ: &str) -> serde_json::Value {
    let mut column = plain_col(name, description, typ, 0);
    column["format"] = serde_json::Value::from("name");
    column
}

// ── Pods ──────────────────────────────────────────────────────────────────────

fn build_pod_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the pod", "string"),
        col("Ready", "Fraction of containers that are ready", "string"),
        col("Status", "Phase of the pod", "string"),
        col(
            "Restarts",
            "Total restarts across all containers",
            "integer",
        ),
        col("Age", "Time since creation", "string"),
        col("IP", "Pod IP address", "string"),
        col("Node", "Node the pod is assigned to", "string"),
        col("Nominated Node", "Node nominated for preemption", "string"),
        col("Readiness Gates", "Readiness gate conditions", "string"),
    ];

    let rows: Vec<serde_json::Value> = objects.into_iter().map(pod_row).collect();

    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PodStatusView {
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    container_statuses: Option<Vec<ContainerStatusView>>,
    #[serde(rename = "podIP", default)]
    pod_ip: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContainerStatusView {
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    restart_count: i64,
    #[serde(default)]
    state: Option<ContainerStateView>,
}

#[derive(Deserialize, Default)]
struct ContainerStateView {
    #[serde(default)]
    waiting: Option<ContainerStateReasonView>,
    #[serde(default)]
    terminated: Option<ContainerStateReasonView>,
}

#[derive(Deserialize, Default)]
struct ContainerStateReasonView {
    reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PodSpecView {
    /// Only the count matters here (fallback total when containerStatuses is absent);
    /// per-container fields are never read, so shape beyond array length is ignored.
    #[serde(default)]
    containers: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    node_name: Option<String>,
}

fn pod_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let status: PodStatusView = PodStatusView::deserialize(&obj["status"]).unwrap_or_default();
    let spec: PodSpecView = PodSpecView::deserialize(&obj["spec"]).unwrap_or_default();

    let phase = status.phase.as_deref().unwrap_or("Unknown");

    let total = status
        .container_statuses
        .as_ref()
        .map(|cs| cs.len())
        .unwrap_or(spec.containers.len());

    let ready_count = status
        .container_statuses
        .as_ref()
        .map(|cs| cs.iter().filter(|c| c.ready).count())
        .unwrap_or(0);

    let restarts: i64 = status
        .container_statuses
        .as_ref()
        .map(|cs| cs.iter().map(|c| c.restart_count).sum())
        .unwrap_or(0);

    let display_status = pod_display_status(
        meta.deletion_timestamp.as_deref(),
        phase,
        status.container_statuses.as_deref(),
    );

    let pod_ip = status.pod_ip.unwrap_or_else(|| "<none>".to_string());
    let node_name = spec.node_name.unwrap_or_else(|| "<none>".to_string());

    let ready_str = format!("{ready_count}/{total}");

    let object_ref = make_object_ref(&obj, "Pod");

    serde_json::json!({
        "cells": [
            name,
            ready_str,
            display_status,
            restarts,
            age,
            pod_ip,
            node_name,
            "<none>",
            "<none>"
        ],
        "object": object_ref
    })
}

fn pod_display_status(
    deletion_timestamp: Option<&str>,
    phase: &str,
    container_statuses: Option<&[ContainerStatusView]>,
) -> String {
    if deletion_timestamp.is_some() {
        return "Terminating".to_string();
    }

    if let Some(cs) = container_statuses {
        for c in cs {
            let Some(state) = &c.state else { continue };
            if let Some(reason) = state.waiting.as_ref().and_then(|w| w.reason.as_deref()) {
                if reason != "Completed" {
                    return reason.to_string();
                }
            }
            if let Some(reason) = state.terminated.as_ref().and_then(|t| t.reason.as_deref()) {
                if reason != "Completed" {
                    return reason.to_string();
                }
            }
        }
    }

    phase.to_string()
}

// ── Nodes ─────────────────────────────────────────────────────────────────────

fn build_node_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the node", "string"),
        col("Status", "Node readiness status", "string"),
        col("Roles", "Node roles", "string"),
        col("Age", "Time since creation", "string"),
        col("Version", "Kubelet version", "string"),
        wide_col("Internal-IP", "Internal IP address", "string"),
        wide_col("External-IP", "External IP address", "string"),
        wide_col("OS-Image", "OS image", "string"),
        wide_col("Kernel-Version", "Kernel version", "string"),
        wide_col("Container-Runtime", "Container runtime version", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(node_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NodeStatusView {
    #[serde(default)]
    conditions: Option<Vec<NodeConditionView>>,
    #[serde(default)]
    node_info: Option<NodeInfoView>,
    #[serde(default)]
    addresses: Option<Vec<NodeAddressView>>,
}

#[derive(Deserialize, Default)]
struct NodeConditionView {
    #[serde(rename = "type")]
    type_: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NodeInfoView {
    kubelet_version: Option<String>,
    os_image: Option<String>,
    kernel_version: Option<String>,
    container_runtime_version: Option<String>,
}

#[derive(Deserialize, Default)]
struct NodeAddressView {
    #[serde(rename = "type")]
    type_: Option<String>,
    address: Option<String>,
}

#[derive(Deserialize, Default)]
struct NodeSpecView {
    #[serde(default)]
    unschedulable: bool,
}

fn node_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let status: NodeStatusView = NodeStatusView::deserialize(&obj["status"]).unwrap_or_default();
    let spec: NodeSpecView = NodeSpecView::deserialize(&obj["spec"]).unwrap_or_default();

    // STATUS
    let ready_condition = status
        .conditions
        .as_ref()
        .and_then(|conds| conds.iter().find(|c| c.type_.as_deref() == Some("Ready")));
    let ready_str = ready_condition
        .and_then(|c| c.status.as_deref())
        .map(|s| if s == "True" { "Ready" } else { "NotReady" })
        .unwrap_or("NotReady");
    let node_status = if spec.unschedulable {
        format!("{ready_str},SchedulingDisabled")
    } else {
        ready_str.to_string()
    };

    // ROLES
    let roles = meta
        .labels
        .as_ref()
        .map(|labels| {
            let prefix = "node-role.kubernetes.io/";
            let mut roles: Vec<&str> = labels
                .keys()
                .filter_map(|k| k.strip_prefix(prefix))
                .collect();
            roles.sort();
            if roles.is_empty() {
                "<none>".to_string()
            } else {
                roles.join(",")
            }
        })
        .unwrap_or_else(|| "<none>".to_string());

    let internal_ip = status
        .addresses
        .as_ref()
        .and_then(|addrs| {
            addrs
                .iter()
                .find(|a| a.type_.as_deref() == Some("InternalIP"))
        })
        .and_then(|a| a.address.clone())
        .unwrap_or_else(|| "<none>".to_string());
    let external_ip = status
        .addresses
        .as_ref()
        .and_then(|addrs| {
            addrs
                .iter()
                .find(|a| a.type_.as_deref() == Some("ExternalIP"))
        })
        .and_then(|a| a.address.clone())
        .unwrap_or_else(|| "<none>".to_string());

    let node_info = status.node_info.unwrap_or_default();
    let version = node_info
        .kubelet_version
        .unwrap_or_else(|| "<none>".to_string());
    let os_image = node_info.os_image.unwrap_or_else(|| "<none>".to_string());
    let kernel_version = node_info
        .kernel_version
        .unwrap_or_else(|| "<none>".to_string());
    let container_runtime = node_info
        .container_runtime_version
        .unwrap_or_else(|| "<none>".to_string());

    let object_ref = make_object_ref(&obj, "Node");
    serde_json::json!({
        "cells": [name, node_status, roles, age, version, internal_ip, external_ip, os_image, kernel_version, container_runtime],
        "object": object_ref
    })
}

// ── Deployments ───────────────────────────────────────────────────────────────

fn build_deployment_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the deployment", "string"),
        col("Ready", "Ready/desired replicas", "string"),
        col("Up-To-Date", "Updated replicas", "integer"),
        col("Available", "Available replicas", "integer"),
        col("Age", "Time since creation", "string"),
        wide_col("Containers", "Container names", "string"),
        wide_col("Images", "Container images", "string"),
        wide_col("Selector", "Label selector", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(deployment_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

/// Shared by Deployment/ReplicaSet/StatefulSet/DaemonSet: all four model
/// `spec.template.spec.containers` (and DaemonSet additionally `.nodeSelector`)
/// with the identical PodTemplateSpec shape.
#[derive(Deserialize, Default, Clone)]
struct ContainerView {
    name: Option<String>,
    image: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PodTemplateSpecView {
    #[serde(default)]
    containers: Vec<ContainerView>,
    #[serde(default)]
    node_selector: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
struct PodTemplateView {
    #[serde(default)]
    spec: PodTemplateSpecView,
}

/// CONTAINERS/IMAGES columns must preserve declaration order (not sort) so a
/// container's name at index N still lines up with its image at index N.
fn container_names_and_images(containers: &[ContainerView]) -> (String, String) {
    let names = containers
        .iter()
        .filter_map(|c| c.name.as_deref())
        .collect::<Vec<_>>()
        .join(",");
    let images = containers
        .iter()
        .filter_map(|c| c.image.as_deref())
        .collect::<Vec<_>>()
        .join(",");
    (names, images)
}

/// Shared by Deployment/ReplicaSet/StatefulSet: all three expose `spec.replicas`
/// and `spec.selector.matchLabels` with identical shape.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct WorkloadSpecView {
    #[serde(default)]
    replicas: Option<i64>,
    #[serde(default)]
    selector: Option<LabelSelectorView>,
    #[serde(default)]
    template: PodTemplateView,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LabelSelectorView {
    #[serde(default)]
    match_labels: Option<BTreeMap<String, String>>,
}

/// Shared by Deployment/ReplicaSet/StatefulSet: the real Kubernetes API models
/// all three kinds' status with this same `replicas`/`readyReplicas`/
/// `updatedReplicas`/`availableReplicas` field set (each kind just uses a subset).
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReplicaStatusView {
    #[serde(default)]
    replicas: Option<i64>,
    #[serde(default)]
    ready_replicas: Option<i64>,
    #[serde(default)]
    updated_replicas: Option<i64>,
    #[serde(default)]
    available_replicas: Option<i64>,
}

fn deployment_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: WorkloadSpecView = WorkloadSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: ReplicaStatusView =
        ReplicaStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let desired = spec.replicas.unwrap_or(0);
    let ready = status.ready_replicas.unwrap_or(0);
    let up_to_date = status.updated_replicas.unwrap_or(0);
    let available = status.available_replicas.unwrap_or(0);
    let ready_str = format!("{ready}/{desired}");

    let (containers, images) = container_names_and_images(&spec.template.spec.containers);
    let selector = label_map_to_string(spec.selector.and_then(|s| s.match_labels).as_ref());

    let object_ref = make_object_ref(&obj, "Deployment");
    serde_json::json!({
        "cells": [name, ready_str, up_to_date, available, age, containers, images, selector],
        "object": object_ref
    })
}

// ── Services ──────────────────────────────────────────────────────────────────

fn build_service_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the service", "string"),
        col("Type", "Service type", "string"),
        col("Cluster-IP", "Cluster IP", "string"),
        col("External-IP", "External IPs", "string"),
        col("Port(s)", "Ports", "string"),
        col("Age", "Time since creation", "string"),
        wide_col("Selector", "Label selector", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(service_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ServiceSpecView {
    #[serde(rename = "type", default)]
    type_: Option<String>,
    #[serde(rename = "clusterIP", default)]
    cluster_ip: Option<String>,
    #[serde(rename = "externalIPs", default)]
    external_ips: Option<Vec<String>>,
    #[serde(default)]
    ports: Option<Vec<ServicePortView>>,
    #[serde(default)]
    selector: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize, Default)]
struct ServicePortView {
    #[serde(default)]
    port: i64,
    protocol: Option<String>,
    #[serde(rename = "nodePort", default)]
    node_port: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ServiceStatusView {
    #[serde(default)]
    load_balancer: Option<LoadBalancerStatusView>,
}

#[derive(Deserialize, Default)]
struct LoadBalancerStatusView {
    #[serde(default)]
    ingress: Option<Vec<LoadBalancerIngressView>>,
}

#[derive(Deserialize, Default)]
struct LoadBalancerIngressView {
    ip: Option<String>,
    hostname: Option<String>,
}

fn service_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: ServiceSpecView = ServiceSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: ServiceStatusView =
        ServiceStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let svc_type = spec.type_.unwrap_or_else(|| "<none>".to_string());
    let cluster_ip = spec.cluster_ip.unwrap_or_else(|| "<none>".to_string());

    // External IP: externalIPs[0] → loadBalancer.ingress[0].ip → .hostname → <none>
    let external_ip = spec
        .external_ips
        .as_ref()
        .and_then(|ips| ips.first())
        .cloned()
        .or_else(|| {
            status
                .load_balancer
                .as_ref()
                .and_then(|lb| lb.ingress.as_ref())
                .and_then(|ing| ing.first())
                .and_then(|i| i.ip.clone().or_else(|| i.hostname.clone()))
        })
        .unwrap_or_else(|| "<none>".to_string());

    // PORT(S)
    let ports = spec
        .ports
        .as_ref()
        .map(|ps| {
            ps.iter()
                .map(|p| {
                    let proto = p.protocol.as_deref().unwrap_or("TCP");
                    match p.node_port {
                        Some(np) => format!("{}:{np}/{proto}", p.port),
                        None => format!("{}/{proto}", p.port),
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();

    let selector = label_map_to_string(spec.selector.as_ref());

    let object_ref = make_object_ref(&obj, "Service");
    serde_json::json!({
        "cells": [name, svc_type, cluster_ip, external_ip, ports, age, selector],
        "object": object_ref
    })
}

// ── ReplicaSets ───────────────────────────────────────────────────────────────

fn build_replicaset_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the replicaset", "string"),
        col("Desired", "Desired replicas", "integer"),
        col("Current", "Current replicas", "integer"),
        col("Ready", "Ready replicas", "integer"),
        col("Age", "Time since creation", "string"),
        wide_col("Containers", "Container names", "string"),
        wide_col("Images", "Container images", "string"),
        wide_col("Selector", "Label selector", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(replicaset_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn replicaset_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: WorkloadSpecView = WorkloadSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: ReplicaStatusView =
        ReplicaStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let desired = spec.replicas.unwrap_or(0);
    let current = status.replicas.unwrap_or(0);
    let ready = status.ready_replicas.unwrap_or(0);

    let (containers, images) = container_names_and_images(&spec.template.spec.containers);
    let selector = label_map_to_string(spec.selector.and_then(|s| s.match_labels).as_ref());

    let object_ref = make_object_ref(&obj, "ReplicaSet");
    serde_json::json!({
        "cells": [name, desired, current, ready, age, containers, images, selector],
        "object": object_ref
    })
}

// ── StatefulSets ──────────────────────────────────────────────────────────────

fn build_statefulset_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the statefulset", "string"),
        col("Ready", "Ready/desired replicas", "string"),
        col("Age", "Time since creation", "string"),
        wide_col("Containers", "Container names", "string"),
        wide_col("Images", "Container images", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(statefulset_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn statefulset_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: WorkloadSpecView = WorkloadSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: ReplicaStatusView =
        ReplicaStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let desired = spec.replicas.unwrap_or(0);
    let ready = status.ready_replicas.unwrap_or(0);
    let ready_str = format!("{ready}/{desired}");

    let (containers, images) = container_names_and_images(&spec.template.spec.containers);

    let object_ref = make_object_ref(&obj, "StatefulSet");
    serde_json::json!({
        "cells": [name, ready_str, age, containers, images],
        "object": object_ref
    })
}

// ── DaemonSets ────────────────────────────────────────────────────────────────

fn build_daemonset_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the daemonset", "string"),
        col("Desired", "Desired number scheduled", "integer"),
        col("Current", "Current number scheduled", "integer"),
        col("Ready", "Number ready", "integer"),
        col("Up-To-Date", "Updated number scheduled", "integer"),
        col("Available", "Number available", "integer"),
        col("Node Selector", "Node selector", "string"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(daemonset_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct DaemonSetStatusView {
    #[serde(default)]
    desired_number_scheduled: i64,
    #[serde(default)]
    current_number_scheduled: i64,
    #[serde(default)]
    number_ready: i64,
    #[serde(default)]
    updated_number_scheduled: i64,
    #[serde(default)]
    number_available: i64,
}

#[derive(Deserialize, Default)]
struct DaemonSetSpecView {
    #[serde(default)]
    template: PodTemplateView,
}

fn daemonset_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let status: DaemonSetStatusView =
        DaemonSetStatusView::deserialize(&obj["status"]).unwrap_or_default();
    let spec: DaemonSetSpecView = DaemonSetSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let node_selector = label_map_to_string(spec.template.spec.node_selector.as_ref());

    let object_ref = make_object_ref(&obj, "DaemonSet");
    serde_json::json!({
        "cells": [
            name,
            status.desired_number_scheduled,
            status.current_number_scheduled,
            status.number_ready,
            status.updated_number_scheduled,
            status.number_available,
            node_selector,
            age
        ],
        "object": object_ref
    })
}

// ── Namespaces ────────────────────────────────────────────────────────────────

fn build_namespace_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the namespace", "string"),
        col("Status", "Phase of the namespace", "string"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(namespace_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
struct NamespaceStatusView {
    phase: Option<String>,
}

fn namespace_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let status: NamespaceStatusView =
        NamespaceStatusView::deserialize(&obj["status"]).unwrap_or_default();
    let status = status.phase.unwrap_or_else(|| "<none>".to_string());
    let object_ref = make_object_ref(&obj, "Namespace");
    serde_json::json!({
        "cells": [name, status, age],
        "object": object_ref
    })
}

// ── PriorityClasses ───────────────────────────────────────────────────────────

fn build_priorityclass_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name must be unique within a namespace. Is required when creating resources, although some resources may allow a client to request the generation of an appropriate name automatically. Name is primarily intended for creation idempotence and configuration definition. Cannot be updated. More info: https://kubernetes.io/docs/concepts/overview/working-with-objects/names#names", "string"),
        col("Value", "value represents the integer value of this priority class. This is the actual priority that pods receive when they have the name of this class in their pod spec.", "integer"),
        col("Global-Default", "globalDefault specifies whether this PriorityClass should be considered as the default priority for pods that do not have any priority class. Only one PriorityClass can be marked as `globalDefault`. However, if more than one PriorityClasses exists with their `globalDefault` field set to true, the smallest value of such global default PriorityClasses will be used as the default priority.", "boolean"),
        col("Age", "Time since creation", "string"),
        col("PreemptionPolicy", "preemptionPolicy is the Policy for preempting pods with lower priority. One of Never, PreemptLowerPriority. Defaults to PreemptLowerPriority if unset.", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(priorityclass_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn priorityclass_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let value = obj["value"].as_i64().unwrap_or(0);
    let global_default = obj["globalDefault"].as_bool().unwrap_or(false);
    let preemption_policy = obj["preemptionPolicy"].as_str().unwrap_or("");
    let object_ref = make_object_ref(&obj, "PriorityClass");
    serde_json::json!({
        "cells": [name, value, global_default, age, preemption_policy],
        "object": object_ref
    })
}

// ── ConfigMaps ────────────────────────────────────────────────────────────────

fn build_configmap_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the configmap", "string"),
        col("Data", "Number of data keys", "integer"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(configmap_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ConfigMapDataView {
    #[serde(default)]
    data: Option<BTreeMap<String, String>>,
    #[serde(default)]
    binary_data: Option<BTreeMap<String, String>>,
}

fn configmap_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let fields: ConfigMapDataView = ConfigMapDataView::deserialize(&obj).unwrap_or_default();
    let data_count = fields.data.map(|m| m.len()).unwrap_or(0)
        + fields.binary_data.map(|m| m.len()).unwrap_or(0);
    let object_ref = make_object_ref(&obj, "ConfigMap");
    serde_json::json!({
        "cells": [name, data_count as i64, age],
        "object": object_ref
    })
}

// ── Secrets ───────────────────────────────────────────────────────────────────

fn build_secret_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the secret", "string"),
        col("Type", "Secret type", "string"),
        col("Data", "Number of data keys", "integer"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(secret_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
struct SecretDataView {
    #[serde(rename = "type", default)]
    type_: Option<String>,
    #[serde(default)]
    data: Option<BTreeMap<String, String>>,
}

fn secret_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let fields: SecretDataView = SecretDataView::deserialize(&obj).unwrap_or_default();
    let secret_type = fields.type_.unwrap_or_else(|| "<none>".to_string());
    let data_count = fields.data.map(|m| m.len()).unwrap_or(0);
    let object_ref = make_object_ref(&obj, "Secret");
    serde_json::json!({
        "cells": [name, secret_type, data_count as i64, age],
        "object": object_ref
    })
}

// ── ServiceAccounts ───────────────────────────────────────────────────────────

fn build_serviceaccount_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the serviceaccount", "string"),
        col("Secrets", "Number of secrets", "integer"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(serviceaccount_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
struct ServiceAccountView {
    /// Only the count matters here; individual secret-reference fields are never read.
    #[serde(default)]
    secrets: Vec<serde::de::IgnoredAny>,
}

fn serviceaccount_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let fields: ServiceAccountView = ServiceAccountView::deserialize(&obj).unwrap_or_default();
    let object_ref = make_object_ref(&obj, "ServiceAccount");
    serde_json::json!({
        "cells": [name, fields.secrets.len() as i64, age],
        "object": object_ref
    })
}

// ── Jobs ──────────────────────────────────────────────────────────────────────

fn build_job_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the job", "string"),
        col("Status", "Job status", "string"),
        col("Completions", "Completions", "string"),
        col("Duration", "Duration of the job", "string"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(job_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobStatusView {
    completion_time: Option<String>,
    start_time: Option<String>,
    #[serde(default)]
    active: i64,
    #[serde(default)]
    succeeded: i64,
}

#[derive(Deserialize, Default)]
struct JobSpecView {
    completions: Option<i64>,
}

fn job_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let job_status: JobStatusView = JobStatusView::deserialize(&obj["status"]).unwrap_or_default();
    let job_spec: JobSpecView = JobSpecView::deserialize(&obj["spec"]).unwrap_or_default();

    let completion_time = job_status.completion_time.as_deref();
    let start_time = job_status.start_time.as_deref();
    let active = job_status.active;

    let status = if completion_time.is_some() {
        "Complete"
    } else if active > 0 {
        "Running"
    } else {
        "Failed"
    };

    let succeeded = job_status.succeeded;
    let total_completions = job_spec.completions.unwrap_or(1);
    let completions = format!("{succeeded}/{total_completions}");

    let duration = match (start_time, completion_time) {
        (Some(start), Some(end)) => {
            match (parse_rfc3339_to_secs(start), parse_rfc3339_to_secs(end)) {
                (Some(s), Some(e)) => {
                    let elapsed = e.saturating_sub(s);
                    let mins = elapsed / 60;
                    let hours = mins / 60;
                    let days = hours / 24;
                    if days >= 1 {
                        format!("{days}d")
                    } else if hours >= 1 {
                        format!("{hours}h")
                    } else if mins >= 1 {
                        format!("{mins}m")
                    } else {
                        format!("{elapsed}s")
                    }
                }
                _ => "<none>".to_string(),
            }
        }
        _ => "<none>".to_string(),
    };

    let object_ref = make_object_ref(&obj, "Job");
    serde_json::json!({
        "cells": [name, status, completions, duration, age],
        "object": object_ref
    })
}

// ── CronJobs ──────────────────────────────────────────────────────────────────

fn build_cronjob_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the cronjob", "string"),
        col("Schedule", "Cron schedule", "string"),
        col("Timezone", "Timezone", "string"),
        col("Suspend", "Suspended", "string"),
        col("Active", "Active jobs", "integer"),
        col("Last Schedule", "Last schedule time", "string"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(cronjob_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CronJobSpecView {
    schedule: Option<String>,
    time_zone: Option<String>,
    #[serde(default)]
    suspend: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CronJobStatusView {
    /// Only the count matters here; individual active-job-reference fields are never read.
    #[serde(default)]
    active: Vec<serde::de::IgnoredAny>,
    last_schedule_time: Option<String>,
}

fn cronjob_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: CronJobSpecView = CronJobSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: CronJobStatusView =
        CronJobStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let schedule = spec.schedule.unwrap_or_else(|| "<none>".to_string());
    let timezone = spec.time_zone.unwrap_or_else(|| "<none>".to_string());
    let suspend = if spec.suspend { "True" } else { "False" };
    let active = status.active.len() as i64;
    let last_schedule = status
        .last_schedule_time
        .as_deref()
        .map(age_string)
        .unwrap_or_else(|| "<none>".to_string());

    let object_ref = make_object_ref(&obj, "CronJob");
    serde_json::json!({
        "cells": [name, schedule, timezone, suspend, active, last_schedule, age],
        "object": object_ref
    })
}

// ── PersistentVolumeClaims ───────────────────────────────────────────────────

fn build_pvc_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the persistentvolumeclaim", "string"),
        col("Status", "Phase the claim is in", "string"),
        col("Volume", "Name of the bound persistentvolume", "string"),
        col("Capacity", "Size of the bound volume", "string"),
        col("Access Modes", "Access modes of the bound volume", "string"),
        col(
            "StorageClass",
            "Name of the requested storage class",
            "string",
        ),
        col(
            "VolumeAttributesClass",
            "Name of the requested volume attributes class",
            "string",
        ),
        col("Age", "Time since creation", "string"),
        wide_col("VolumeMode", "Filesystem or Block mode", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(pvc_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PvcSpecView {
    #[serde(default)]
    volume_name: Option<String>,
    #[serde(default)]
    storage_class_name: Option<String>,
    #[serde(default)]
    volume_attributes_class_name: Option<String>,
    #[serde(default)]
    volume_mode: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PvcStatusView {
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    access_modes: Option<Vec<String>>,
    #[serde(default)]
    capacity: Option<BTreeMap<String, String>>,
}

fn pvc_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: PvcSpecView = PvcSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: PvcStatusView = PvcStatusView::deserialize(&obj["status"]).unwrap_or_default();

    // Upstream only reports the bound volume's actual capacity/access modes once
    // spec.volumeName is set; before binding it must stay blank, not the request size.
    let (capacity, access_modes) = if spec.volume_name.as_deref().unwrap_or("").is_empty() {
        (String::new(), String::new())
    } else {
        let capacity = status
            .capacity
            .as_ref()
            .and_then(|c| c.get("storage"))
            .map(|q| canonical_quantity(q))
            .unwrap_or_default();
        let modes = access_modes_short_string(status.access_modes.as_deref().unwrap_or(&[]));
        (capacity, modes)
    };

    let status_phase = if meta.deletion_timestamp.is_some() {
        "Terminating".to_string()
    } else {
        status.phase.unwrap_or_default()
    };
    let volume = spec.volume_name.unwrap_or_default();
    let storage_class = storage_class_column(&meta, spec.storage_class_name);
    let volume_attributes_class = spec
        .volume_attributes_class_name
        .unwrap_or_else(|| "<unset>".to_string());
    let volume_mode = spec.volume_mode.unwrap_or_else(|| "<unset>".to_string());

    let object_ref = make_object_ref(&obj, "PersistentVolumeClaim");
    serde_json::json!({
        "cells": [
            name,
            status_phase,
            volume,
            capacity,
            access_modes,
            storage_class,
            volume_attributes_class,
            age,
            volume_mode
        ],
        "object": object_ref
    })
}

// ── PersistentVolumes ─────────────────────────────────────────────────────────

fn build_pv_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the persistentvolume", "string"),
        col("Capacity", "Size of the volume", "string"),
        col("Access Modes", "Access modes of the volume", "string"),
        col(
            "Reclaim Policy",
            "What happens to the volume when its claim is deleted",
            "string",
        ),
        col("Status", "Phase the volume is in", "string"),
        col(
            "Claim",
            "Bound persistentvolumeclaim, as namespace/name",
            "string",
        ),
        col("StorageClass", "Name of the storage class", "string"),
        col(
            "VolumeAttributesClass",
            "Name of the volume attributes class",
            "string",
        ),
        col(
            "Reason",
            "Reason the volume is in its current status",
            "string",
        ),
        col("Age", "Time since creation", "string"),
        wide_col("VolumeMode", "Filesystem or Block mode", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(pv_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

#[derive(Deserialize, Default)]
struct PvClaimRefView {
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PvSpecView {
    #[serde(default)]
    capacity: Option<BTreeMap<String, String>>,
    #[serde(default)]
    access_modes: Option<Vec<String>>,
    #[serde(default)]
    persistent_volume_reclaim_policy: Option<String>,
    #[serde(default)]
    claim_ref: Option<PvClaimRefView>,
    #[serde(default)]
    storage_class_name: Option<String>,
    #[serde(default)]
    volume_attributes_class_name: Option<String>,
    #[serde(default)]
    volume_mode: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PvStatusView {
    #[serde(default)]
    phase: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn pv_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));

    let spec: PvSpecView = PvSpecView::deserialize(&obj["spec"]).unwrap_or_default();
    let status: PvStatusView = PvStatusView::deserialize(&obj["status"]).unwrap_or_default();

    let capacity = spec
        .capacity
        .as_ref()
        .and_then(|c| c.get("storage"))
        .map(|q| canonical_quantity(q))
        .unwrap_or_default();
    let access_modes = access_modes_short_string(spec.access_modes.as_deref().unwrap_or(&[]));
    let reclaim_policy = spec.persistent_volume_reclaim_policy.unwrap_or_default();
    let status_phase = if meta.deletion_timestamp.is_some() {
        "Terminating".to_string()
    } else {
        status.phase.unwrap_or_default()
    };
    let claim = spec
        .claim_ref
        .map(|c| {
            format!(
                "{}/{}",
                c.namespace.unwrap_or_default(),
                c.name.unwrap_or_default()
            )
        })
        .unwrap_or_default();
    let storage_class = storage_class_column(&meta, spec.storage_class_name);
    let volume_attributes_class = spec
        .volume_attributes_class_name
        .unwrap_or_else(|| "<unset>".to_string());
    let reason = status.reason.unwrap_or_default();
    let volume_mode = spec.volume_mode.unwrap_or_else(|| "<unset>".to_string());

    let object_ref = make_object_ref(&obj, "PersistentVolume");
    serde_json::json!({
        "cells": [
            name,
            capacity,
            access_modes,
            reclaim_policy,
            status_phase,
            claim,
            storage_class,
            volume_attributes_class,
            reason,
            age,
            volume_mode
        ],
        "object": object_ref
    })
}

/// Mirrors upstream `helper.GetPersistentVolumeClaimClass`/`GetPersistentVolumeClass`:
/// the legacy beta annotation is checked before spec.storageClassName, since older
/// clients/controllers may still set only the annotation.
fn storage_class_column(meta: &ObjectMeta, spec_storage_class_name: Option<String>) -> String {
    meta.annotations
        .as_ref()
        .and_then(|a| a.get("volume.beta.kubernetes.io/storage-class"))
        .cloned()
        .or(spec_storage_class_name)
        .unwrap_or_default()
}

/// Mirrors upstream `helper.GetAccessModesAsString`: modes are always rendered
/// in this fixed order (RWO,ROX,RWX,RWOP), not the order they appear in the spec.
fn access_modes_short_string(modes: &[String]) -> String {
    let mut parts = Vec::new();
    if modes.iter().any(|m| m == "ReadWriteOnce") {
        parts.push("RWO");
    }
    if modes.iter().any(|m| m == "ReadOnlyMany") {
        parts.push("ROX");
    }
    if modes.iter().any(|m| m == "ReadWriteMany") {
        parts.push("RWX");
    }
    if modes.iter().any(|m| m == "ReadWriteOncePod") {
        parts.push("RWOP");
    }
    parts.join(",")
}

// ── Generic ───────────────────────────────────────────────────────────────────

// ── CertificateSigningRequests ────────────────────────────────────────────────

fn build_csr_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the resource", "string"),
        col("Age", "Time since creation", "string"),
        col(
            "SignerName",
            "Signer indicates the requested signer, and is a qualified name.",
            "string",
        ),
        col(
            "Requestor",
            "Information about the requesting user. Populated by the API server on creation.",
            "string",
        ),
        col(
            "RequestedDuration",
            "expirationSeconds is the requested duration of validity of the issued certificate.",
            "string",
        ),
        col(
            "Condition",
            "Conditions applied to the request, such as approval or denial.",
            "string",
        ),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(csr_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn csr_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let signer = match obj["spec"]["signerName"].as_str() {
        Some(s) if !s.is_empty() => s,
        _ => "<none>",
    };
    let requestor = obj["spec"]["username"].as_str().unwrap_or("");
    let duration = obj["spec"]["expirationSeconds"]
        .as_i64()
        .map_or_else(|| "<none>".to_string(), human_duration);
    serde_json::json!({
        "cells": [name, age, signer, requestor, duration, csr_condition_string(&obj)],
        "object": make_object_ref(&obj, "CertificateSigningRequest")
    })
}

/// Upstream `extractCSRStatus`: Denied beats Approved beats Pending, then `,Failed` and
/// `,Issued` suffixes.
fn csr_condition_string(obj: &serde_json::Value) -> String {
    let has = |ty: &str| {
        obj["status"]["conditions"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c["type"] == ty))
    };
    let mut s = if has("Denied") {
        "Denied"
    } else if has("Approved") {
        "Approved"
    } else {
        "Pending"
    }
    .to_string();
    if has("Failed") {
        s.push_str(",Failed");
    }
    if obj["status"]["certificate"]
        .as_str()
        .is_some_and(|c| !c.is_empty())
    {
        s.push_str(",Issued");
    }
    s
}

/// Port of apimachinery `duration.HumanDuration` for whole seconds.
fn human_duration(secs: i64) -> String {
    if secs < 0 {
        return if secs < -1 { "<invalid>" } else { "0s" }.to_string();
    }
    if secs < 120 {
        return format!("{secs}s");
    }
    let minutes = secs / 60;
    if minutes < 10 {
        return match secs % 60 {
            0 => format!("{minutes}m"),
            s => format!("{minutes}m{s}s"),
        };
    }
    if minutes < 180 {
        return format!("{minutes}m");
    }
    let hours = secs / 3600;
    if hours < 8 {
        return match minutes % 60 {
            0 => format!("{hours}h"),
            m => format!("{hours}h{m}m"),
        };
    }
    if hours < 48 {
        return format!("{hours}h");
    }
    if hours < 24 * 8 {
        return match hours % 24 {
            0 => format!("{}d", hours / 24),
            h => format!("{}d{h}h", hours / 24),
        };
    }
    if hours < 24 * 365 * 2 {
        return format!("{}d", hours / 24);
    }
    if hours < 24 * 365 * 8 {
        return match (hours / 24) % 365 {
            0 => format!("{}y", hours / 24 / 365),
            d => format!("{}y{d}d", hours / 24 / 365),
        };
    }
    format!("{}y", hours / 24 / 365)
}

// ── HorizontalPodAutoscalers ──────────────────────────────────────────────────

fn build_hpa_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the resource", "string"),
        col(
            "Reference",
            "scaleTargetRef points to the target resource to scale.",
            "string",
        ),
        col(
            "Targets",
            "metrics contains the specifications used to calculate the desired replica count.",
            "string",
        ),
        col(
            "MinPods",
            "minReplicas is the lower limit for the number of replicas to which the autoscaler can scale down.",
            "string",
        ),
        col(
            "MaxPods",
            "maxReplicas is the upper limit for the number of replicas to which the autoscaler can scale up.",
            "string",
        ),
        col(
            "Replicas",
            "currentReplicas is current number of replicas of pods managed by this autoscaler.",
            "string",
        ),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(hpa_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn hpa_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let spec = &obj["spec"];
    let reference = format!(
        "{}/{}",
        spec["scaleTargetRef"]["kind"].as_str().unwrap_or(""),
        spec["scaleTargetRef"]["name"].as_str().unwrap_or("")
    );
    let min_pods = spec["minReplicas"]
        .as_i64()
        .map_or_else(|| "<unset>".to_string(), |n| n.to_string());
    serde_json::json!({
        "cells": [
            name,
            reference,
            format_hpa_metrics(&obj),
            min_pods,
            spec["maxReplicas"].as_i64().unwrap_or(0),
            obj["status"]["currentReplicas"].as_i64().unwrap_or(0),
            age
        ],
        "object": make_object_ref(&obj, "HorizontalPodAutoscaler")
    })
}

/// Port of printers.go `formatHPAMetrics`. An autoscaling/v1 object has no `metrics` list, so
/// its single CPU target is read as the Resource metric upstream's v1-to-internal conversion
/// produces.
fn format_hpa_metrics(obj: &serde_json::Value) -> String {
    let v1_cpu = obj["spec"]["targetCPUUtilizationPercentage"]
        .as_i64()
        .map(|target| {
            let spec = serde_json::json!({
                "type": "Resource",
                "resource": {"name": "cpu", "target": {"type": "Utilization", "averageUtilization": target}}
            });
            let status = match obj["status"]["currentCPUUtilizationPercentage"].as_i64() {
                Some(cur) => serde_json::json!({
                    "type": "Resource",
                    "resource": {"name": "cpu", "current": {"averageUtilization": cur}}
                }),
                None => serde_json::Value::Null,
            };
            (spec, status)
        });
    let (specs, statuses): (Vec<serde_json::Value>, Vec<serde_json::Value>) = match v1_cpu {
        Some((s, st)) => (vec![s], vec![st]),
        None => (
            obj["spec"]["metrics"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            obj["status"]["currentMetrics"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
        ),
    };
    if specs.is_empty() {
        return "<none>".to_string();
    }
    const MAX: usize = 2;
    let quantity = |v: &serde_json::Value| -> Option<String> {
        v.as_str()
            .map(canonical_quantity)
            .or_else(|| v.as_i64().map(|n| n.to_string()))
    };
    let qty_or = |v: &serde_json::Value, default: &str| quantity(v).unwrap_or(default.to_string());
    let percent = |v: &serde_json::Value| v.as_i64().map(|n| format!("{n}%"));
    let mut list: Vec<String> = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        let status = statuses.get(i).unwrap_or(&serde_json::Value::Null);
        let entry = match spec["type"].as_str().unwrap_or("") {
            kind @ ("External" | "Object") => {
                let key = kind.to_ascii_lowercase();
                let (s, st) = (&spec[&key], &status[&key]);
                if let Some(avg) = quantity(&s["target"]["averageValue"]) {
                    format!(
                        "{}/{avg} (avg)",
                        qty_or(&st["current"]["averageValue"], "<unknown>")
                    )
                } else {
                    let current = if st.is_null() {
                        "<unknown>".to_string()
                    } else {
                        qty_or(&st["current"]["value"], "<nil>")
                    };
                    format!("{current}/{}", qty_or(&s["target"]["value"], "<nil>"))
                }
            }
            "Pods" => {
                let current = if status["pods"].is_null() {
                    "<unknown>".to_string()
                } else {
                    qty_or(&status["pods"]["current"]["averageValue"], "<nil>")
                };
                format!(
                    "{current}/{}",
                    qty_or(&spec["pods"]["target"]["averageValue"], "<nil>")
                )
            }
            kind @ ("Resource" | "ContainerResource") => {
                let key = if kind == "Resource" {
                    "resource"
                } else {
                    "containerResource"
                };
                let (s, st) = (&spec[key], &status[key]);
                let rname = s["name"].as_str().unwrap_or("");
                if let Some(avg) = quantity(&s["target"]["averageValue"]) {
                    let current = if st.is_null() {
                        "<unknown>".to_string()
                    } else {
                        qty_or(&st["current"]["averageValue"], "<nil>")
                    };
                    format!("{rname}: {current}/{avg}")
                } else {
                    let current = percent(&st["current"]["averageUtilization"])
                        .unwrap_or_else(|| "<unknown>".to_string());
                    let target = percent(&s["target"]["averageUtilization"])
                        .unwrap_or_else(|| "<auto>".to_string());
                    format!("{rname}: {current}/{target}")
                }
            }
            _ => "<unknown type>".to_string(),
        };
        list.push(entry);
    }
    let count = list.len();
    list.truncate(MAX);
    let joined = list.join(", ");
    if count > MAX {
        format!("{joined} + {} more...", count - MAX)
    } else {
        joined
    }
}

// ── APIServices ───────────────────────────────────────────────────────────────

fn build_apiservice_table(
    objects: impl IntoIterator<Item = serde_json::Value>,
) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the resource", "string"),
        col(
            "Service",
            "The reference to the service that hosts this API endpoint.",
            "string",
        ),
        col("Available", "Whether this service is available.", "string"),
        col("Age", "Time since creation", "string"),
    ];
    let rows: Vec<serde_json::Value> = objects.into_iter().map(apiservice_row).collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn apiservice_row(obj: serde_json::Value) -> serde_json::Value {
    let meta = parse_metadata(&obj);
    let name = meta.name.clone().unwrap_or_default();
    let age = age_string(meta.creation_timestamp.as_deref().unwrap_or(""));
    let service = if obj["spec"]["service"].is_object() {
        format!(
            "{}/{}",
            obj["spec"]["service"]["namespace"].as_str().unwrap_or(""),
            obj["spec"]["service"]["name"].as_str().unwrap_or("")
        )
    } else {
        "Local".to_string()
    };
    let available = obj["status"]["conditions"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["type"] == "Available"))
        .map_or_else(
            || "Unknown".to_string(),
            |c| {
                let status = c["status"].as_str().unwrap_or("");
                match c["reason"].as_str() {
                    Some(reason) if status != "True" && !reason.is_empty() => {
                        format!("{status} ({reason})")
                    }
                    _ => status.to_string(),
                }
            },
        );
    serde_json::json!({
        "cells": [name, service, available, age],
        "object": make_object_ref(&obj, "APIService")
    })
}

fn build_generic_table(objects: impl IntoIterator<Item = serde_json::Value>) -> serde_json::Value {
    let columns = vec![
        col("Name", "Name of the resource", "string"),
        col("Age", "Time since creation", "string"),
    ];

    let rows: Vec<serde_json::Value> = objects.into_iter().map(generic_row).collect();

    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn generic_row(obj: serde_json::Value) -> serde_json::Value {
    let name = obj["metadata"]["name"].as_str().unwrap_or("").to_string();
    let creation_ts = obj["metadata"]["creationTimestamp"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let age = age_string(&creation_ts);
    let object_ref = make_object_ref(&obj, "");
    serde_json::json!({
        "cells": [name, age],
        "object": object_ref
    })
}

// ── Remaining built-in kinds ──────────────────────────────────────────────────

type Cells = Vec<serde_json::Value>;

fn kind_table(
    columns: Vec<serde_json::Value>,
    kind: &str,
    objects: impl IntoIterator<Item = serde_json::Value>,
    row: impl Fn(&serde_json::Value) -> Cells,
) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = objects
        .into_iter()
        .map(|obj| serde_json::json!({"cells": row(&obj), "object": make_object_ref(&obj, kind)}))
        .collect();
    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": columns,
        "rows": rows
    })
}

fn text(v: &serde_json::Value) -> &str {
    v.as_str().unwrap_or("")
}

/// Upstream `translateTimestampSince`: an unset or unparsable timestamp reads `<unknown>`.
fn since(v: &serde_json::Value) -> String {
    age_string(text(v))
}

fn name_and_age(obj: &serde_json::Value, middle: Cells) -> Cells {
    let mut cells = vec![obj["metadata"]["name"].clone()];
    cells.extend(middle);
    cells.push(since(&obj["metadata"]["creationTimestamp"]).into());
    cells
}

fn count(v: &serde_json::Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

fn labels_cell(v: &serde_json::Value) -> String {
    let map: Option<BTreeMap<String, String>> = serde_json::from_value(v.clone()).ok();
    label_map_to_string(map.as_ref())
}

fn container_cells(containers: &serde_json::Value) -> (String, String) {
    let names: Vec<&str> = containers
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|c| text(&c["name"]))
        .collect();
    let images: Vec<&str> = containers
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|c| text(&c["image"]))
        .collect();
    (names.join(","), images.join(","))
}

/// `IntOrString.String()`.
fn int_or_string(v: &serde_json::Value) -> Option<String> {
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_str().map(str::to_string))
}

fn list_with_more(list: &[String], more: bool, total: usize, max: usize) -> String {
    let joined = list.join(",");
    if more {
        format!("{joined} + {} more...", total - max)
    } else if joined.is_empty() {
        "<unset>".to_string()
    } else {
        joined
    }
}

fn podtemplate_row(obj: &serde_json::Value) -> Cells {
    let template = &obj["template"];
    let (names, images) = container_cells(&template["spec"]["containers"]);
    vec![
        obj["metadata"]["name"].clone(),
        names.into(),
        images.into(),
        labels_cell(&template["metadata"]["labels"]).into(),
    ]
}

fn pdb_row(obj: &serde_json::Value) -> Cells {
    let or_na = |v: &serde_json::Value| int_or_string(v).unwrap_or_else(|| "N/A".to_string());
    name_and_age(
        obj,
        vec![
            or_na(&obj["spec"]["minAvailable"]).into(),
            or_na(&obj["spec"]["maxUnavailable"]).into(),
            obj["status"]["disruptionsAllowed"]
                .as_i64()
                .unwrap_or(0)
                .into(),
        ],
    )
}

fn replicationcontroller_row(obj: &serde_json::Value) -> Cells {
    let (names, images) = container_cells(&obj["spec"]["template"]["spec"]["containers"]);
    let mut cells = name_and_age(
        obj,
        vec![
            obj["spec"]["replicas"].as_i64().unwrap_or(0).into(),
            obj["status"]["replicas"].as_i64().unwrap_or(0).into(),
            obj["status"]["readyReplicas"].as_i64().unwrap_or(0).into(),
        ],
    );
    cells.extend([
        names.into(),
        images.into(),
        labels_cell(&obj["spec"]["selector"]).into(),
    ]);
    cells
}

fn endpoints_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![format_endpoints(&obj["subsets"]).into()])
}

/// Port of printers.go `formatEndpoints` (ports filter nil).
fn format_endpoints(subsets: &serde_json::Value) -> String {
    let subsets = subsets.as_array().map_or(&[][..], Vec::as_slice);
    if subsets.is_empty() {
        return "<none>".to_string();
    }
    const MAX: usize = 3;
    let mut list: Vec<String> = Vec::new();
    let mut more = false;
    let mut total = 0;
    for ss in subsets {
        let addresses = ss["addresses"].as_array().map_or(&[][..], Vec::as_slice);
        let ports = ss["ports"].as_array().map_or(&[][..], Vec::as_slice);
        if ports.is_empty() {
            total += addresses.len();
            for addr in addresses {
                if list.len() == MAX {
                    more = true;
                    break;
                }
                list.push(text(&addr["ip"]).to_string());
            }
            continue;
        }
        for port in ports {
            total += addresses.len();
            for addr in addresses {
                if list.len() == MAX {
                    more = true;
                    break;
                }
                let ip = text(&addr["ip"]);
                let port = port["port"].as_i64().unwrap_or(0);
                list.push(if ip.contains(':') {
                    format!("[{ip}]:{port}")
                } else {
                    format!("{ip}:{port}")
                });
            }
        }
    }
    let joined = list.join(",");
    if more {
        format!("{joined} + {} more...", total - MAX)
    } else {
        joined
    }
}

fn endpointslice_row(obj: &serde_json::Value) -> Cells {
    const MAX: usize = 3;
    let ports: Vec<String> = obj["ports"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|p| match (p["port"].as_i64(), p["name"].as_str()) {
            (Some(n), _) => n.to_string(),
            (None, Some(name)) => name.to_string(),
            (None, None) => "*".to_string(),
        })
        .collect();
    let addresses: Vec<String> = obj["endpoints"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .flat_map(|e| e["addresses"].as_array().map_or(&[][..], Vec::as_slice))
        .map(|a| text(a).to_string())
        .collect();
    let shown = |all: &[String]| {
        list_with_more(&all[..all.len().min(MAX)], all.len() > MAX, all.len(), MAX)
    };
    name_and_age(
        obj,
        vec![
            obj["addressType"].clone(),
            shown(&ports).into(),
            shown(&addresses).into(),
        ],
    )
}

fn event_row(obj: &serde_json::Value) -> Cells {
    // events.k8s.io/v1 and core/v1 share storage, so either field spelling may be present.
    let pick = |keys: &[&str]| {
        keys.iter()
            .map(|k| &obj[*k])
            .find(|v| !v.is_null())
            .unwrap_or(&serde_json::Value::Null)
    };
    let involved = pick(&["involvedObject", "regarding"]);
    let series = &obj["series"];
    let first = pick(&["firstTimestamp", "deprecatedFirstTimestamp"]);
    let first_seen = if text(first).is_empty() {
        since(&obj["eventTime"])
    } else {
        since(first)
    };
    let last = pick(&["lastTimestamp", "deprecatedLastTimestamp"]);
    let mut last_seen = if text(last).is_empty() {
        first_seen.clone()
    } else {
        since(last)
    };
    let mut events = pick(&["count", "deprecatedCount"]).as_i64().unwrap_or(0);
    if series.is_object() {
        last_seen = since(&series["lastObservedTime"]);
        events = series["count"].as_i64().unwrap_or(0);
    } else if events == 0 {
        events = 1;
    }
    let kind = text(&involved["kind"]).to_lowercase();
    let target = if text(&involved["name"]).is_empty() {
        kind
    } else {
        format!("{kind}/{}", text(&involved["name"]))
    };
    let source = pick(&["source", "deprecatedSource"]);
    let component = [
        &source["component"],
        &obj["reportingController"],
        &obj["reportingComponent"],
    ]
    .into_iter()
    .map(text)
    .find(|s| !s.is_empty())
    .unwrap_or("");
    let instance = [&source["host"], &obj["reportingInstance"]]
        .into_iter()
        .map(text)
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let source = if instance.is_empty() {
        component.to_string()
    } else {
        format!("{component}, {instance}")
    };
    vec![
        last_seen.into(),
        obj["type"].clone(),
        obj["reason"].clone(),
        target.into(),
        involved["fieldPath"].clone(),
        source.into(),
        text(pick(&["message", "note"])).trim().into(),
        first_seen.into(),
        events.into(),
        obj["metadata"]["name"].clone(),
    ]
}

fn resourcequota_row(obj: &serde_json::Value) -> Cells {
    let (mut requests, mut limits) = (Vec::new(), Vec::new());
    let hard: BTreeMap<String, serde_json::Value> =
        serde_json::from_value(obj["status"]["hard"].clone()).unwrap_or_default();
    for (resource, hard_qty) in &hard {
        let used = int_or_string(&obj["status"]["used"][resource])
            .map_or_else(|| "0".to_string(), |q| canonical_quantity(&q));
        let entry = format!(
            "{resource}: {used}/{}",
            int_or_string(hard_qty).map_or_else(String::new, |q| canonical_quantity(&q))
        );
        if resource.starts_with("limits.") {
            limits.push(entry);
        } else {
            requests.push(entry);
        }
    }
    name_and_age(
        obj,
        vec![requests.join(", ").into(), limits.join(", ").into()],
    )
}

fn controllerrevision_row(obj: &serde_json::Value) -> Cells {
    let controller = obj["metadata"]["ownerReferences"]
        .as_array()
        .and_then(|refs| refs.iter().find(|r| r["controller"] == true))
        .map_or_else(
            || "<none>".to_string(),
            |r| {
                let group = text(&r["apiVersion"])
                    .split_once('/')
                    .map_or("", |(g, _)| g);
                let kind = text(&r["kind"]);
                let group_kind = if group.is_empty() {
                    kind.to_string()
                } else {
                    format!("{kind}.{group}")
                };
                if group_kind.is_empty() {
                    text(&r["name"]).to_string()
                } else {
                    format!("{}/{}", group_kind.to_lowercase(), text(&r["name"]))
                }
            },
        );
    name_and_age(
        obj,
        vec![
            controller.into(),
            obj["revision"].as_i64().unwrap_or(0).into(),
        ],
    )
}

fn ingress_row(obj: &serde_json::Value) -> Cells {
    const MAX: usize = 3;
    let rules = obj["spec"]["rules"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut hosts: Vec<&str> = Vec::new();
    let mut more = false;
    for rule in rules {
        if hosts.len() == MAX {
            more = true;
        }
        if !more && !text(&rule["host"]).is_empty() {
            hosts.push(text(&rule["host"]));
        }
    }
    let hosts = if hosts.is_empty() {
        "*".to_string()
    } else if more {
        format!("{} + {} more...", hosts.join(","), rules.len() - MAX)
    } else {
        hosts.join(",")
    };
    let addresses: std::collections::BTreeSet<&str> = obj["status"]["loadBalancer"]["ingress"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|i| {
            [&i["ip"], &i["hostname"]]
                .into_iter()
                .map(text)
                .find(|s| !s.is_empty())
        })
        .collect();
    let ports = if count(&obj["spec"]["tls"]) > 0 {
        "80, 443"
    } else {
        "80"
    };
    name_and_age(
        obj,
        vec![
            obj["spec"]["ingressClassName"]
                .as_str()
                .unwrap_or("<none>")
                .into(),
            hosts.into(),
            addresses.into_iter().collect::<Vec<_>>().join(",").into(),
            ports.into(),
        ],
    )
}

fn ingressclass_row(obj: &serde_json::Value) -> Cells {
    let params = &obj["spec"]["parameters"];
    let parameters = if params.is_object() {
        let group = params["apiGroup"]
            .as_str()
            .map_or_else(String::new, |g| format!(".{g}"));
        format!("{}{group}/{}", text(&params["kind"]), text(&params["name"]))
    } else {
        "<none>".to_string()
    };
    let mut cells = name_and_age(
        obj,
        vec![obj["spec"]["controller"].clone(), parameters.into()],
    );
    if obj["metadata"]["annotations"]["ingressclass.kubernetes.io/is-default-class"] == "true" {
        cells[0] = format!("{} (default)", text(&obj["metadata"]["name"])).into();
    }
    cells
}

fn networkpolicy_row(obj: &serde_json::Value) -> Cells {
    name_and_age(
        obj,
        vec![format_label_selector(&obj["spec"]["podSelector"]).into()],
    )
}

/// Port of `metav1.FormatLabelSelector`: requirements sorted by key, `<none>` when empty.
fn format_label_selector(selector: &serde_json::Value) -> String {
    let mut requirements: Vec<(String, String)> = Vec::new();
    if let Some(labels) = selector["matchLabels"].as_object() {
        for (k, v) in labels {
            requirements.push((k.clone(), format!("{k}={}", text(v))));
        }
    }
    for expr in selector["matchExpressions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
    {
        let key = text(&expr["key"]);
        let mut values: Vec<&str> = expr["values"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(text)
            .collect();
        values.sort_unstable();
        let rendered = match text(&expr["operator"]) {
            "In" if !values.is_empty() => format!("{key} in ({})", values.join(",")),
            "NotIn" if !values.is_empty() => format!("{key} notin ({})", values.join(",")),
            "Exists" if values.is_empty() => key.to_string(),
            "DoesNotExist" if values.is_empty() => format!("!{key}"),
            _ => return "<error>".to_string(),
        };
        requirements.push((key.to_string(), rendered));
    }
    requirements.sort_by(|a, b| a.0.cmp(&b.0));
    if requirements.is_empty() {
        return "<none>".to_string();
    }
    requirements
        .into_iter()
        .map(|(_, r)| r)
        .collect::<Vec<_>>()
        .join(",")
}

fn servicecidr_row(obj: &serde_json::Value) -> Cells {
    let cidrs: Vec<&str> = obj["spec"]["cidrs"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(text)
        .collect();
    name_and_age(obj, vec![cidrs.join(",").into()])
}

/// Upstream appends the Age cell here although the printer declares no Age column; the
/// extra cell is dropped so every row matches its column count.
fn ipaddress_row(obj: &serde_json::Value) -> Cells {
    let parent = &obj["spec"]["parentRef"];
    let parent_ref = if parent.is_object() {
        let mut s = group_resource(&parent["group"], &parent["resource"]).to_lowercase();
        if !text(&parent["namespace"]).is_empty() {
            s = format!("{s}/{}", text(&parent["namespace"]));
        }
        format!("{s}/{}", text(&parent["name"]))
    } else {
        "<none>".to_string()
    };
    vec![obj["metadata"]["name"].clone(), parent_ref.into()]
}

/// `schema.GroupResource.String()`.
fn group_resource(group: &serde_json::Value, resource: &serde_json::Value) -> String {
    match text(group) {
        "" => text(resource).to_string(),
        g => format!("{}.{g}", text(resource)),
    }
}

fn rolebinding_row(obj: &serde_json::Value) -> Cells {
    let (mut users, mut groups, mut accounts) = (Vec::new(), Vec::new(), Vec::new());
    for subject in obj["subjects"].as_array().map_or(&[][..], Vec::as_slice) {
        match text(&subject["kind"]) {
            "ServiceAccount" => accounts.push(format!(
                "{}/{}",
                text(&subject["namespace"]),
                text(&subject["name"])
            )),
            "User" => users.push(text(&subject["name"]).to_string()),
            "Group" => groups.push(text(&subject["name"]).to_string()),
            _ => {}
        }
    }
    let mut cells = name_and_age(
        obj,
        vec![format!(
            "{}/{}",
            text(&obj["roleRef"]["kind"]),
            text(&obj["roleRef"]["name"])
        )
        .into()],
    );
    cells.extend([
        users.join(", ").into(),
        groups.join(", ").into(),
        accounts.join(", ").into(),
    ]);
    cells
}

fn is_default_storage_class(obj: &serde_json::Value) -> bool {
    [
        "storageclass.kubernetes.io/is-default-class",
        "storageclass.beta.kubernetes.io/is-default-class",
    ]
    .iter()
    .any(|k| obj["metadata"]["annotations"][*k] == "true")
}

/// Port of `getEffectiveDefaultStorageClass`: the newest default-annotated class wins, the
/// alphabetically first name on a tie.
fn effective_default_storage_class(items: &[serde_json::Value]) -> Option<String> {
    let created =
        |o: &serde_json::Value| parse_rfc3339_to_secs(text(&o["metadata"]["creationTimestamp"]));
    let name = |o: &serde_json::Value| text(&o["metadata"]["name"]).to_string();
    items
        .iter()
        .filter(|o| is_default_storage_class(o))
        .fold(None::<&serde_json::Value>, |best, o| match best {
            None => Some(o),
            Some(b) if created(o) > created(b) => Some(o),
            Some(b) if created(o) == created(b) && name(o) < name(b) => Some(o),
            keep => keep,
        })
        .map(name)
}

fn storageclass_row(obj: &serde_json::Value, effective_default: Option<&str>) -> Cells {
    let name = text(&obj["metadata"]["name"]);
    let shown = if effective_default == Some(name) {
        format!("{name} (default)")
    } else {
        name.to_string()
    };
    let mut cells = name_and_age(
        obj,
        vec![
            obj["provisioner"].clone(),
            obj["reclaimPolicy"].as_str().unwrap_or("Delete").into(),
            obj["volumeBindingMode"]
                .as_str()
                .unwrap_or("Immediate")
                .into(),
            obj["allowVolumeExpansion"]
                .as_bool()
                .unwrap_or(false)
                .into(),
        ],
    );
    cells[0] = shown.into();
    cells
}

fn volumeattributesclass_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![obj["driverName"].clone()])
}

fn volumeattachment_row(obj: &serde_json::Value) -> Cells {
    name_and_age(
        obj,
        vec![
            obj["spec"]["attacher"].clone(),
            text(&obj["spec"]["source"]["persistentVolumeName"]).into(),
            obj["spec"]["nodeName"].clone(),
            obj["status"]["attached"].as_bool().unwrap_or(false).into(),
        ],
    )
}

fn csinode_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![count(&obj["spec"]["drivers"]).into()])
}

fn csidriver_row(obj: &serde_json::Value) -> Cells {
    let spec = &obj["spec"];
    let flag = |key: &str, default: bool| spec[key].as_bool().unwrap_or(default);
    let join = |v: &serde_json::Value, f: fn(&serde_json::Value) -> &str| {
        v.as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(f)
            .collect::<Vec<_>>()
            .join(",")
    };
    let token_requests = if spec["tokenRequests"].is_array() {
        join(&spec["tokenRequests"], |t| text(&t["audience"]))
    } else {
        "<unset>".to_string()
    };
    let modes = join(&spec["volumeLifecycleModes"], text);
    name_and_age(
        obj,
        vec![
            flag("attachRequired", true).into(),
            flag("podInfoOnMount", false).into(),
            flag("storageCapacity", false).into(),
            token_requests.into(),
            flag("requiresRepublish", false).into(),
            if modes.is_empty() {
                "<none>".to_string()
            } else {
                modes
            }
            .into(),
        ],
    )
}

fn csistoragecapacity_row(obj: &serde_json::Value) -> Cells {
    let capacity = obj["capacity"]
        .as_str()
        .map_or_else(|| "<unset>".to_string(), canonical_quantity);
    vec![
        obj["metadata"]["name"].clone(),
        obj["storageClassName"].clone(),
        capacity.into(),
    ]
}

fn runtimeclass_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![obj["handler"].clone()])
}

fn lease_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![text(&obj["spec"]["holderIdentity"]).into()])
}

fn leasecandidate_row(obj: &serde_json::Value) -> Cells {
    let spec = &obj["spec"];
    name_and_age(
        obj,
        vec![
            spec["leaseName"].clone(),
            spec["binaryVersion"].clone(),
            spec["emulationVersion"].clone(),
        ],
    )
}

fn flowschema_row(obj: &serde_json::Value) -> Cells {
    let spec = &obj["spec"];
    let dangling = obj["status"]["conditions"]
        .as_array()
        .and_then(|cs| cs.iter().find(|c| c["type"] == "Dangling"))
        .map_or("?", |c| text(&c["status"]));
    vec![
        obj["metadata"]["name"].clone(),
        spec["priorityLevelConfiguration"]["name"].clone(),
        spec["matchingPrecedence"].as_i64().unwrap_or(0).into(),
        spec["distinguisherMethod"]["type"]
            .as_str()
            .unwrap_or("<none>")
            .into(),
        since(&obj["metadata"]["creationTimestamp"]).into(),
        dangling.into(),
    ]
}

fn prioritylevel_row(obj: &serde_json::Value) -> Cells {
    let limited = &obj["spec"]["limited"];
    let none = || serde_json::Value::from("<none>");
    let (mut shares, mut queues, mut hand_size, mut length_limit) =
        (none(), none(), none(), none());
    if limited.is_object() {
        shares = limited["nominalConcurrencyShares"]
            .as_i64()
            .unwrap_or(0)
            .into();
        let queuing = &limited["limitResponse"]["queuing"];
        if queuing.is_object() {
            queues = queuing["queues"].as_i64().unwrap_or(0).into();
            hand_size = queuing["handSize"].as_i64().unwrap_or(0).into();
            length_limit = queuing["queueLengthLimit"].as_i64().unwrap_or(0).into();
        }
    }
    name_and_age(
        obj,
        vec![
            obj["spec"]["type"].clone(),
            shares,
            queues,
            hand_size,
            length_limit,
        ],
    )
}

fn webhook_configuration_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![count(&obj["webhooks"]).into()])
}

fn admissionpolicy_row(obj: &serde_json::Value, rules: &str) -> Cells {
    let kind = &obj["spec"]["paramKind"];
    let param_kind = if kind.is_object() {
        format!("{}/{}", text(&kind["apiVersion"]), text(&kind["kind"]))
    } else {
        "<unset>".to_string()
    };
    name_and_age(
        obj,
        vec![count(&obj["spec"][rules]).into(), param_kind.into()],
    )
}

fn admissionpolicybinding_row(obj: &serde_json::Value) -> Cells {
    let param_ref = &obj["spec"]["paramRef"];
    let param = if !text(&param_ref["name"]).is_empty() {
        match text(&param_ref["namespace"]) {
            "" => format!("*/{}", text(&param_ref["name"])),
            ns => format!("{ns}/{}", text(&param_ref["name"])),
        }
    } else if param_ref["selector"].is_object() {
        label_selector_debug_string(&param_ref["selector"])
    } else {
        "<unset>".to_string()
    };
    name_and_age(obj, vec![obj["spec"]["policyName"].clone(), param.into()])
}

/// The generated protobuf `LabelSelector.String()` upstream prints for a selector-only ParamRef.
fn label_selector_debug_string(selector: &serde_json::Value) -> String {
    let labels: BTreeMap<&str, &str> = selector["matchLabels"]
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.as_str(), text(v))).collect())
        .unwrap_or_default();
    let labels: String = labels.iter().map(|(k, v)| format!("{k}: {v},")).collect();
    let expressions: String = selector["matchExpressions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .map(|e| {
            let values: Vec<&str> = e["values"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .map(text)
                .collect();
            format!(
                "LabelSelectorRequirement{{Key:{},Operator:{},Values:[{}],}},",
                text(&e["key"]),
                text(&e["operator"]),
                values.join(" ")
            )
        })
        .collect();
    format!(
        "&LabelSelector{{MatchLabels:map[string]string{{{labels}}},MatchExpressions:[]LabelSelectorRequirement{{{expressions}}},}}"
    )
}

fn clustertrustbundle_row(obj: &serde_json::Value) -> Cells {
    let signer = match text(&obj["spec"]["signerName"]) {
        "" => "<none>",
        s => s,
    };
    vec![obj["metadata"]["name"].clone(), signer.into()]
}

fn podcertificaterequest_row(obj: &serde_json::Value) -> Cells {
    let state = obj["status"]["conditions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .fold("Pending", |state, c| match text(&c["type"]) {
            "Issued" => "Issued",
            "Denied" => "Denied",
            "Failed" => "Failed",
            _ => state,
        });
    let spec = &obj["spec"];
    vec![
        obj["metadata"]["name"].clone(),
        spec["podName"].clone(),
        spec["serviceAccountName"].clone(),
        spec["nodeName"].clone(),
        spec["signerName"].clone(),
        state.into(),
        labels_cell(&spec["unverifiedUserAnnotations"]).into(),
    ]
}

fn name_age_row(obj: &serde_json::Value) -> Cells {
    name_and_age(obj, vec![])
}

fn resourceclaim_row(obj: &serde_json::Value) -> Cells {
    let mut states = Vec::new();
    let deleting = !obj["metadata"]["deletionTimestamp"].is_null();
    if deleting {
        states.push("deleted");
    }
    if obj["status"]["allocation"].is_null() {
        if !deleting {
            states.push("pending");
        }
    } else {
        states.push("allocated");
        if count(&obj["status"]["reservedFor"]) > 0 {
            states.push("reserved");
        }
    }
    name_and_age(obj, vec![states.join(",").into()])
}

fn resourceslice_row(obj: &serde_json::Value) -> Cells {
    let spec = &obj["spec"];
    name_and_age(
        obj,
        vec![
            text(&spec["nodeName"]).into(),
            spec["driver"].clone(),
            spec["pool"]["name"].clone(),
        ],
    )
}

fn devicetaintrule_row(obj: &serde_json::Value) -> Cells {
    let taint = &obj["spec"]["taint"];
    let time_added = if taint["timeAdded"].is_null() {
        String::new()
    } else {
        since(&taint["timeAdded"])
    };
    name_and_age(
        obj,
        vec![
            taint["key"].clone(),
            text(&taint["value"]).into(),
            taint["effect"].clone(),
            time_added.into(),
        ],
    )
}

fn storageversionmigration_row(obj: &serde_json::Value) -> Cells {
    let resource = &obj["spec"]["resource"];
    let status = obj["status"]["conditions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|c| c["status"] == "True")
        .fold("Unknown", |status, c| match text(&c["type"]) {
            t @ ("Running" | "Failed" | "Succeeded") => t,
            _ => status,
        });
    vec![
        obj["metadata"]["name"].clone(),
        group_resource(&resource["group"], &resource["resource"]).into(),
        status.into(),
    ]
}

// ── Quantities ────────────────────────────────────────────────────────────────

/// Canonical text of a Kubernetes quantity, as `resource.Quantity.String()` prints it: `1000m`
/// reads `1`, `2000` reads `2k`, `1536Mi` stays binary. Unparsable input prints as written.
fn canonical_quantity(raw: &str) -> String {
    parse_canonical_quantity(raw).unwrap_or_else(|| raw.to_string())
}

/// Bound on a quantity's decimal exponent so the arithmetic below cannot overflow on
/// user-supplied input; larger exponents print as written.
const MAX_QUANTITY_EXPONENT: u32 = 1_000_000;

fn parse_canonical_quantity(raw: &str) -> Option<String> {
    #[derive(PartialEq)]
    enum Format {
        Binary,
        DecimalSi,
        DecimalExponent,
    }
    let (negative, rest) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let number_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let (number, suffix) = rest.split_at(number_end);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.len() + fraction.len() == 0 || whole.len() + fraction.len() > 18 {
        return None;
    }
    let mut mantissa: i128 = format!("{whole}{fraction}").parse().ok()?;
    let mut exponent = -(fraction.len() as i32);
    let format = match suffix {
        "Ki" | "Mi" | "Gi" | "Ti" | "Pi" | "Ei" => {
            let power = ["Ki", "Mi", "Gi", "Ti", "Pi", "Ei"]
                .iter()
                .position(|s| *s == suffix)?
                + 1;
            mantissa *= 1024i128.pow(power as u32);
            Format::Binary
        }
        "n" | "u" | "m" | "" | "k" | "M" | "G" | "T" | "P" | "E" => {
            exponent += match suffix {
                "n" => -9,
                "u" => -6,
                "m" => -3,
                "" => 0,
                "k" => 3,
                "M" => 6,
                "G" => 9,
                "T" => 12,
                "P" => 15,
                _ => 18,
            };
            Format::DecimalSi
        }
        _ => {
            let digits = suffix.strip_prefix(['e', 'E'])?;
            let signed = digits.strip_prefix('+').unwrap_or(digits);
            let parsed = signed.parse::<i32>().ok()?;
            if parsed.unsigned_abs() > MAX_QUANTITY_EXPONENT {
                return None;
            }
            exponent += parsed;
            Format::DecimalExponent
        }
    };
    let sign = if negative && mantissa != 0 { "-" } else { "" };
    if mantissa == 0 {
        return Some("0".to_string());
    }
    if format == Format::Binary {
        let magnitude_below_1024 = exponent < 0 && mantissa < 1024 * 10i128.pow(-exponent as u32)
            || exponent >= 0 && mantissa < 1024;
        let integral = if exponent < 0 {
            let divisor = 10i128.pow(-exponent as u32);
            (mantissa % divisor == 0).then_some(mantissa / divisor)
        } else {
            Some(mantissa * 10i128.pow(exponent as u32))
        };
        if let (false, Some(mut n)) = (magnitude_below_1024, integral) {
            let mut power = 0;
            while power < 6 && n % 1024 == 0 {
                n /= 1024;
                power += 1;
            }
            let suffix = ["", "Ki", "Mi", "Gi", "Ti", "Pi", "Ei"][power];
            return Some(format!("{sign}{n}{suffix}"));
        }
    }
    while mantissa % 10 == 0 {
        mantissa /= 10;
        exponent += 1;
    }
    match exponent.rem_euclid(3) {
        1 => {
            mantissa *= 10;
            exponent -= 1;
        }
        2 => {
            mantissa *= 100;
            exponent -= 2;
        }
        _ => {}
    }
    let suffix = if format == Format::DecimalExponent {
        if exponent == 0 {
            String::new()
        } else {
            format!("e{exponent}")
        }
    } else {
        match exponent {
            -9 => "n".to_string(),
            -6 => "u".to_string(),
            -3 => "m".to_string(),
            0 => String::new(),
            3 => "k".to_string(),
            6 => "M".to_string(),
            9 => "G".to_string(),
            12 => "T".to_string(),
            15 => "P".to_string(),
            18 => "E".to_string(),
            other => format!("e{other}"),
        }
    };
    Some(format!("{sign}{mantissa}{suffix}"))
}

// ── Custom resources ──────────────────────────────────────────────────────────

/// Table cell for a printer-column value, shaped by the column's declared type like upstream's
/// `cellForJSONValue`; a value that does not fit the type renders as an empty cell.
fn printer_cell(column_type: &str, value: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match (column_type, value) {
        (_, Value::Null) => Value::Null,
        ("string", Value::String(_)) => value.clone(),
        ("string", other) => Value::String(super::jsonpath::print_value(other)),
        ("integer", Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .map_or(Value::Null, Value::from),
        ("number", Value::Number(_)) | ("boolean", Value::Bool(_)) => value.clone(),
        ("date", Value::String(s)) => match parse_rfc3339_to_secs(s) {
            Some(_) => Value::String(age_string(s)),
            None => Value::String("<invalid>".to_string()),
        },
        _ => Value::Null,
    }
}

/// Table for custom resources: `Name` plus the CRD version's `additionalPrinterColumns`, or
/// `Name`/`Age` when the version declares none.
pub fn build_cr_table(
    columns: &[CustomResourceColumnDefinition],
    objects: Vec<serde_json::Value>,
) -> serde_json::Value {
    let default_age;
    let columns = if columns.is_empty() {
        default_age = [CustomResourceColumnDefinition {
            name: "Age".to_string(),
            column_type: "date".to_string(),
            format: String::new(),
            description: "CreationTimestamp is a timestamp representing the server time when \
                          this object was created. It is not guaranteed to be set in \
                          happens-before order across separate operations. Clients may not set \
                          this value. It is represented in RFC3339 form and is in UTC."
                .to_string(),
            priority: 0,
            json_path: ".metadata.creationTimestamp".to_string(),
        }];
        &default_age[..]
    } else {
        columns
    };
    // A column whose path fails to parse yields empty cells; CRD validation rejects those on
    // write, so this only guards CRDs stored before the field was validated.
    let paths: Vec<Vec<super::jsonpath::Node>> = columns
        .iter()
        .map(|c| super::jsonpath::parse(&c.json_path).unwrap_or_default())
        .collect();

    let mut definitions = vec![serde_json::json!({
        "name": "Name",
        "type": "string",
        "format": "name",
        "description": "Name must be unique within a namespace. Is required when creating \
                        resources, although some resources may allow a client to request the \
                        generation of an appropriate name automatically. Name is primarily \
                        intended for creation idempotence and configuration definition. Cannot \
                        be updated. More info: https://kubernetes.io/docs/concepts/overview/working-with-objects/names#names",
        "priority": 0
    })];
    for c in columns {
        let description = if c.description.is_empty() {
            format!(
                "Custom resource definition column (in JSONPath format): {}",
                c.json_path
            )
        } else {
            c.description.clone()
        };
        let mut def = serde_json::json!({
            "name": c.name,
            "type": c.column_type,
            "description": description,
            "priority": c.priority
        });
        if !c.format.is_empty() {
            def["format"] = serde_json::Value::from(c.format.clone());
        }
        definitions.push(def);
    }

    let rows: Vec<serde_json::Value> = objects
        .into_iter()
        .map(|obj| {
            let mut cells = vec![serde_json::Value::from(
                obj["metadata"]["name"].as_str().unwrap_or(""),
            )];
            for (c, segs) in columns.iter().zip(&paths) {
                cells.push(
                    super::jsonpath::first_result(segs, &obj)
                        .map_or(serde_json::Value::Null, |v| printer_cell(&c.column_type, v)),
                );
            }
            let object_ref = make_object_ref(&obj, "");
            serde_json::json!({ "cells": cells, "object": object_ref })
        })
        .collect();

    serde_json::json!({
        "apiVersion": "meta.k8s.io/v1",
        "kind": "Table",
        "columnDefinitions": definitions,
        "rows": rows
    })
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// Deserialize `obj.metadata` once per row via the shared `ObjectMeta` type instead of
/// every kind repeating its own raw `obj["metadata"]["name"]`/`["creationTimestamp"]` walk.
fn parse_metadata(obj: &serde_json::Value) -> ObjectMeta {
    ObjectMeta::deserialize(&obj["metadata"]).unwrap_or_default()
}

fn label_map_to_string(labels: Option<&BTreeMap<String, String>>) -> String {
    match labels {
        None => "<none>".to_string(),
        Some(m) if m.is_empty() => "<none>".to_string(),
        Some(m) => {
            let mut pairs: Vec<String> = m.iter().map(|(k, v)| format!("{k}={v}")).collect();
            pairs.sort();
            pairs.join(",")
        }
    }
}

fn make_object_ref(obj: &serde_json::Value, default_kind: &str) -> serde_json::Value {
    let api_version = obj["apiVersion"].as_str().unwrap_or("v1");
    let kind = obj["kind"].as_str().unwrap_or(default_kind);
    let metadata = &obj["metadata"];
    serde_json::json!({
        "apiVersion": api_version,
        "kind": kind,
        "metadata": metadata
    })
}

fn parse_rfc3339_to_secs(ts: &str) -> Option<u64> {
    // Minimal RFC3339 parse: YYYY-MM-DDTHH:MM:SSZ (the format secs_to_rfc3339 produces)
    if ts.len() < 19 {
        return None;
    }
    let year: u64 = ts[0..4].parse().ok()?;
    let month: u64 = ts[5..7].parse().ok()?;
    let day: u64 = ts[8..10].parse().ok()?;
    let hour: u64 = ts[11..13].parse().ok()?;
    let minute: u64 = ts[14..16].parse().ok()?;
    let second: u64 = ts[17..19].parse().ok()?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // Days from epoch to start of year
    let days_to_year = days_from_epoch_to_year(year);
    // Days within the year up to this month
    let days_in_year = days_in_year_before_month(year, month) + day - 1;

    let total_days = days_to_year + days_in_year;
    let secs = total_days * 86400 + hour * 3600 + minute * 60 + second;
    Some(secs)
}

fn is_leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_from_epoch_to_year(year: u64) -> u64 {
    if year <= 1970 {
        return 0;
    }
    let y = year - 1970;
    // Full years from 1970 to year-1
    let y4 = (1970 + y - 1) / 4 - 1970 / 4;
    let y100 = (1970 + y - 1) / 100 - 1970 / 100;
    let y400 = (1970 + y - 1) / 400 - 1970 / 400;
    y * 365 + y4 - y100 + y400
}

fn days_in_year_before_month(year: u64, month: u64) -> u64 {
    let leap = is_leap(year);
    let month_days: [u64; 12] = if leap {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    month_days[..(month as usize - 1)].iter().sum()
}

fn age_string(creation_ts: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let created = match parse_rfc3339_to_secs(creation_ts) {
        Some(s) => s,
        None => return "<unknown>".to_string(),
    };

    let elapsed = now.saturating_sub(created);
    let secs = elapsed;
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;

    if days >= 1 {
        format!("{days}d")
    } else if hours >= 1 {
        format!("{hours}h")
    } else if mins >= 1 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
#[path = "table_kind_tests.rs"]
mod kind_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str, path: &str) -> CustomResourceColumnDefinition {
        CustomResourceColumnDefinition {
            name: name.to_string(),
            column_type: ty.to_string(),
            format: String::new(),
            description: String::new(),
            priority: 0,
            json_path: path.to_string(),
        }
    }

    /// kubectl prints an AGE column for every CR; a CRD with no printer columns must still get it.
    #[test]
    fn cr_table_without_printer_columns_defaults_to_name_and_age() {
        let obj = serde_json::json!({
            "metadata": { "name": "a", "creationTimestamp": "2020-01-01T00:00:00Z" }
        });
        let t = build_cr_table(&[], vec![obj]);
        assert_eq!(t["columnDefinitions"][1]["name"], "Age");
        assert_eq!(t["columnDefinitions"][1]["type"], "date");
        let age = t["rows"][0]["cells"][1].as_str().unwrap();
        assert!(
            age.ends_with('d'),
            "an old object renders as days, got {age}"
        );
    }

    #[test]
    fn cr_table_cells_follow_json_path_and_declared_type() {
        let cols = [
            column("Nested", "string", ".spec.a.b"),
            column("First", "string", ".spec.list[0]"),
            column("Quoted", "string", ".metadata.labels.app\\.io/x"),
            column("Num", "integer", ".spec.n"),
            column("Missing", "string", ".spec.nope"),
            column("Wrong", "boolean", ".spec.n"),
        ];
        let obj = serde_json::json!({
            "metadata": { "name": "a", "labels": { "app.io/x": "lbl" } },
            "spec": { "a": { "b": "deep" }, "list": ["x", "y"], "n": 7 }
        });
        let t = build_cr_table(&cols, vec![obj]);
        assert_eq!(
            t["rows"][0]["cells"],
            serde_json::json!(["a", "deep", "x", "lbl", 7, null, null]),
            "a missing path or a value not matching the column type is an empty cell"
        );
    }

    /// `kubectl get` on an operator CRD must show the Ready condition status, not an empty
    /// column: the filter form is what cert-manager and Gateway API ship.
    #[test]
    fn cr_table_cell_follows_condition_filter_path() {
        let cols = [column(
            "Ready",
            "string",
            ".status.conditions[?(@.type==\"Ready\")].status",
        )];
        let obj = serde_json::json!({
            "metadata": { "name": "a" },
            "status": { "conditions": [
                { "type": "Initialized", "status": "True" },
                { "type": "Ready", "status": "False" }
            ] }
        });
        let t = build_cr_table(&cols, vec![obj]);
        assert_eq!(t["rows"][0]["cells"], serde_json::json!(["a", "False"]));
    }

    /// A path that cannot be evaluated against one object must blank that cell, never fail
    /// the whole list.
    #[test]
    fn cr_table_unevaluable_path_is_a_nil_cell_not_an_error() {
        let cols = [
            column("Oob", "string", ".spec.list[9]"),
            column("OnMap", "string", ".spec.m[0]"),
            column("Ok", "string", ".spec.list[-1]"),
        ];
        let obj = serde_json::json!({
            "metadata": { "name": "a" },
            "spec": { "list": ["x", "y"], "m": {} }
        });
        let t = build_cr_table(&cols, vec![obj]);
        assert_eq!(
            t["rows"][0]["cells"],
            serde_json::json!(["a", null, null, "y"])
        );
    }

    /// Upstream prints non-string values in a string column via jsonpath PrintResults:
    /// maps as JSON, floats as Go would.
    #[test]
    fn cr_table_string_column_prints_maps_and_floats_like_upstream() {
        let cols = [
            column("Map", "string", ".spec.m"),
            column("Float", "string", ".spec.f"),
            column("Bool", "string", ".spec.b"),
        ];
        let obj = serde_json::json!({
            "metadata": { "name": "a" },
            "spec": { "m": { "b": 1, "a": [1, "x"] }, "f": 1.5, "b": true }
        });
        let t = build_cr_table(&cols, vec![obj]);
        assert_eq!(
            t["rows"][0]["cells"],
            serde_json::json!(["a", r#"{"a":[1,"x"],"b":1}"#, "1.5", "true"])
        );
    }

    #[test]
    fn wants_table_detects_table_accept_header() {
        assert!(
            wants_table("application/json;as=Table;g=meta.k8s.io;v=v1"),
            "kubectl sends as=Table in Accept — server must detect it to show full pod columns"
        );
        assert!(
            wants_table("application/json;as=Table;g=meta.k8s.io;v=v1,application/json"),
            "kubectl sends comma-separated Accept with as=Table"
        );
        assert!(
            !wants_table("application/json"),
            "plain JSON request must not be treated as Table request"
        );
        assert!(
            !wants_table("application/json;as=PartialObjectMetadata;g=meta.k8s.io;v=v1"),
            "PartialObjectMetadata must not be detected as Table"
        );
    }

    #[test]
    fn build_table_for_pods_returns_pod_columns() {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "my-pod",
                "namespace": "default",
                "creationTimestamp": "2020-01-01T00:00:00Z"
            },
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app"}]
            },
            "status": {
                "phase": "Running",
                "podIP": "10.0.0.5",
                "containerStatuses": [
                    {
                        "name": "app",
                        "ready": true,
                        "restartCount": 3,
                        "state": {"running": {"startedAt": "2020-01-01T00:01:00Z"}}
                    }
                ]
            }
        });

        let table = build_table("", "pods", vec![pod]);

        assert_eq!(table["kind"], "Table");
        assert_eq!(table["apiVersion"], "meta.k8s.io/v1");

        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Ready",
                "Status",
                "Restarts",
                "Age",
                "IP",
                "Node",
                "Nominated Node",
                "Readiness Gates"
            ],
            "kubectl get pods -o wide requires these exact columns to display correctly"
        );

        let rows = table["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "one pod must produce one row");

        let cells = rows[0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-pod", "NAME column must be metadata.name");
        assert_eq!(cells[1], "1/1", "READY must be ready/total container count");
        assert_eq!(cells[2], "Running", "STATUS must be pod phase");
        assert_eq!(
            cells[3], 3,
            "RESTARTS must sum restartCount across all containers"
        );
        assert_eq!(cells[5], "10.0.0.5", "IP must be status.podIP");
        assert_eq!(cells[6], "node-1", "NODE must be spec.nodeName");
        assert_eq!(cells[7], "<none>", "NOMINATED NODE is always <none>");
        assert_eq!(cells[8], "<none>", "READINESS GATES is always <none>");
    }

    #[test]
    fn build_table_for_pods_no_container_statuses_shows_zero_ready() {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "pending-pod",
                "creationTimestamp": "2020-01-01T00:00:00Z"
            },
            "spec": {
                "containers": [{"name": "app"}, {"name": "sidecar"}]
            },
            "status": {
                "phase": "Pending"
            }
        });

        let table = build_table("", "pods", vec![pod]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "0/2",
            "pods with no containerStatuses must show 0/N using spec.containers count"
        );
        assert_eq!(cells[2], "Pending");
        assert_eq!(cells[3], 0);
    }

    #[test]
    fn build_table_for_unknown_resource_returns_name_and_age_only() {
        let obj = serde_json::json!({
            "apiVersion": "custom.io/v1",
            "kind": "Widget",
            "metadata": {
                "name": "my-widget",
                "creationTimestamp": "2020-01-01T00:00:00Z"
            }
        });

        let table = build_table("custom.io", "widgets", vec![obj]);

        assert_eq!(table["kind"], "Table");
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Age"],
            "unknown resources must fall back to Name+Age — typed columns only for known resources"
        );
    }

    #[test]
    fn age_string_formats_durations_correctly() {
        let future = "2099-01-01T00:00:00Z";
        assert_eq!(
            age_string(future),
            "0s",
            "future timestamps (clock skew) must show 0s not negative"
        );

        assert_eq!(
            age_string(""),
            "<unknown>",
            "missing creationTimestamp must display as <unknown> not panic"
        );

        let epoch = "1970-01-01T00:00:00Z";
        let a = age_string(epoch);
        assert!(
            a.ends_with('d'),
            "old timestamp must format as days: got {a}"
        );
    }

    #[test]
    fn pod_terminating_status_overrides_phase() {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "dying-pod",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "deletionTimestamp": "2020-01-02T00:00:00Z"
            },
            "spec": { "containers": [{"name": "app"}] },
            "status": { "phase": "Running" }
        });

        let table = build_table("", "pods", vec![pod]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[2], "Terminating",
            "pod with deletionTimestamp must show Terminating regardless of phase"
        );
    }

    #[test]
    fn table_row_includes_object_metadata() {
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {
                "name": "worker-1",
                "creationTimestamp": "2020-01-01T00:00:00Z"
            }
        });

        let table = build_table("", "nodes", vec![node]);
        let row = &table["rows"][0];
        assert!(
            row["object"].is_object(),
            "each row must include an object field so kubectl can display resource details"
        );
        assert_eq!(row["object"]["metadata"]["name"], "worker-1");
    }

    // ── Node tests ────────────────────────────────────────────────────────────

    #[test]
    fn build_table_for_nodes_returns_correct_columns_and_status() {
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {
                "name": "worker-1",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "labels": {
                    "node-role.kubernetes.io/worker": "",
                    "node-role.kubernetes.io/control-plane": ""
                }
            },
            "spec": {},
            "status": {
                "conditions": [{"type": "Ready", "status": "True"}],
                "nodeInfo": {
                    "kubeletVersion": "v1.28.0",
                    "osImage": "Ubuntu 22.04",
                    "kernelVersion": "5.15.0",
                    "containerRuntimeVersion": "containerd://1.7.0"
                },
                "addresses": [
                    {"type": "InternalIP", "address": "192.168.1.10"},
                    {"type": "ExternalIP", "address": "203.0.113.5"}
                ]
            }
        });

        let table = build_table("", "nodes", vec![node]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Status",
                "Roles",
                "Age",
                "Version",
                "Internal-IP",
                "External-IP",
                "OS-Image",
                "Kernel-Version",
                "Container-Runtime"
            ],
            "kubectl get nodes must show typed node columns not just Name+Age"
        );

        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "worker-1", "NAME must be metadata.name");
        assert_eq!(cells[1], "Ready", "STATUS must reflect Ready condition");
        assert_eq!(
            cells[2], "control-plane,worker",
            "ROLES must join node-role labels sorted alphabetically"
        );
        assert_eq!(cells[4], "v1.28.0", "VERSION must be kubeletVersion");
        assert_eq!(
            cells[5], "192.168.1.10",
            "INTERNAL-IP must come from addresses"
        );
        assert_eq!(
            cells[6], "203.0.113.5",
            "EXTERNAL-IP must come from addresses"
        );
    }

    #[test]
    fn node_unschedulable_appends_scheduling_disabled() {
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"unschedulable": true},
            "status": {
                "conditions": [{"type": "Ready", "status": "True"}],
                "nodeInfo": {}
            }
        });
        let table = build_table("", "nodes", vec![node]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "Ready,SchedulingDisabled",
            "cordoned node must show SchedulingDisabled so operators know it won't accept workloads"
        );
    }

    #[test]
    fn node_no_role_labels_shows_none() {
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "n1", "creationTimestamp": "2020-01-01T00:00:00Z", "labels": {}},
            "spec": {},
            "status": {"conditions": [], "nodeInfo": {}}
        });
        let table = build_table("", "nodes", vec![node]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[2], "<none>",
            "node with no role labels must display <none> not empty string"
        );
    }

    // ── Deployment tests ──────────────────────────────────────────────────────

    #[test]
    fn build_table_for_deployments_returns_correct_columns_and_ready() {
        let dep = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "my-dep", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "myapp"}},
                "template": {
                    "spec": {
                        "containers": [
                            {"name": "web", "image": "nginx:latest"},
                            {"name": "sidecar", "image": "envoy:v1"}
                        ]
                    }
                }
            },
            "status": {"readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2}
        });

        let table = build_table("apps", "deployments", vec![dep]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Ready",
                "Up-To-Date",
                "Available",
                "Age",
                "Containers",
                "Images",
                "Selector"
            ],
            "kubectl get deployments must show typed deployment columns"
        );

        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-dep");
        assert_eq!(cells[1], "2/3", "READY must be readyReplicas/spec.replicas");
        assert_eq!(cells[2], 3, "UP-TO-DATE must be status.updatedReplicas");
        assert_eq!(cells[3], 2, "AVAILABLE must be status.availableReplicas");
        assert_eq!(
            cells[5], "web,sidecar",
            "CONTAINERS must preserve declaration order so names match their images"
        );
        assert_eq!(
            cells[7], "app=myapp",
            "SELECTOR must render matchLabels as k=v"
        );
    }

    // ── Service tests ─────────────────────────────────────────────────────────

    #[test]
    fn build_table_for_services_returns_correct_columns() {
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "type": "NodePort",
                "clusterIP": "10.96.0.1",
                "ports": [{"port": 80, "protocol": "TCP", "nodePort": 30080}],
                "selector": {"app": "web"}
            }
        });

        let table = build_table("", "services", vec![svc]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Type",
                "Cluster-IP",
                "External-IP",
                "Port(s)",
                "Age",
                "Selector"
            ],
            "kubectl get services must show typed service columns"
        );

        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-svc");
        assert_eq!(cells[1], "NodePort", "TYPE must be spec.type");
        assert_eq!(cells[2], "10.96.0.1", "CLUSTER-IP must be spec.clusterIP");
        assert_eq!(cells[3], "<none>", "EXTERNAL-IP must be <none> when absent");
        assert_eq!(cells[4], "80:30080/TCP", "PORT(S) must include nodePort");
        assert_eq!(
            cells[6], "app=web",
            "SELECTOR must render spec.selector as k=v"
        );
    }

    #[test]
    fn service_external_ip_from_loadbalancer_ingress() {
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "lb-svc", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"type": "LoadBalancer", "clusterIP": "10.96.0.2", "ports": []},
            "status": {"loadBalancer": {"ingress": [{"ip": "1.2.3.4"}]}}
        });
        let table = build_table("", "services", vec![svc]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[3], "1.2.3.4",
            "LoadBalancer service must show ingress IP as EXTERNAL-IP"
        );
    }

    // ── ReplicaSet tests ──────────────────────────────────────────────────────

    #[test]
    fn build_table_for_replicasets_returns_correct_columns() {
        let rs = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": {"name": "my-rs", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "x"}},
                "template": {"spec": {"containers": [{"name": "app", "image": "img:v1"}]}}
            },
            "status": {"replicas": 3, "readyReplicas": 2}
        });

        let table = build_table("apps", "replicasets", vec![rs]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Desired",
                "Current",
                "Ready",
                "Age",
                "Containers",
                "Images",
                "Selector"
            ],
            "kubectl get replicasets must show typed columns"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[1], 3, "DESIRED must be spec.replicas");
        assert_eq!(cells[2], 3, "CURRENT must be status.replicas");
        assert_eq!(cells[3], 2, "READY must be status.readyReplicas");
    }

    // ── StatefulSet tests ─────────────────────────────────────────────────────

    #[test]
    fn build_table_for_statefulsets_returns_correct_columns() {
        let sts = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": {"name": "my-sts", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "replicas": 3,
                "template": {"spec": {"containers": [{"name": "db", "image": "pg:15"}]}}
            },
            "status": {"readyReplicas": 3}
        });

        let table = build_table("apps", "statefulsets", vec![sts]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Ready", "Age", "Containers", "Images"],
            "kubectl get statefulsets must show typed columns"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-sts");
        assert_eq!(cells[1], "3/3", "READY must be readyReplicas/spec.replicas");
        assert_eq!(cells[3], "db", "CONTAINERS must list container names");
    }

    // ── DaemonSet tests ───────────────────────────────────────────────────────

    #[test]
    fn build_table_for_daemonsets_returns_correct_columns() {
        let ds = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "DaemonSet",
            "metadata": {"name": "my-ds", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "template": {
                    "spec": {"nodeSelector": {"disktype": "ssd"}, "containers": []}
                }
            },
            "status": {
                "desiredNumberScheduled": 5,
                "currentNumberScheduled": 5,
                "numberReady": 4,
                "updatedNumberScheduled": 5,
                "numberAvailable": 4
            }
        });

        let table = build_table("apps", "daemonsets", vec![ds]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Desired",
                "Current",
                "Ready",
                "Up-To-Date",
                "Available",
                "Node Selector",
                "Age"
            ],
            "kubectl get daemonsets must show typed columns"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[1], 5, "DESIRED must be status.desiredNumberScheduled");
        assert_eq!(cells[3], 4, "READY must be status.numberReady");
        assert_eq!(cells[6], "disktype=ssd", "NODE SELECTOR must render as k=v");
    }

    // ── Namespace tests ───────────────────────────────────────────────────────

    #[test]
    fn build_table_for_namespaces_returns_correct_columns() {
        let ns = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "production", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "status": {"phase": "Active"}
        });

        let table = build_table("", "namespaces", vec![ns]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Status", "Age"],
            "kubectl get namespaces must show Name, Status, Age"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "production");
        assert_eq!(cells[1], "Active", "STATUS must be status.phase");
    }

    /// Without Value/Global-Default columns an operator cannot see which class is the cluster
    /// default or how classes rank without `-o yaml`; cell order must match the columns.
    #[test]
    fn build_table_for_priorityclasses_shows_value_default_and_preemption_policy() {
        let pc = serde_json::json!({
            "apiVersion": "scheduling.k8s.io/v1",
            "kind": "PriorityClass",
            "metadata": {"name": "high", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "value": 1000,
            "globalDefault": true,
            "preemptionPolicy": "Never"
        });
        let table = build_table("scheduling.k8s.io", "priorityclasses", vec![pc]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["Name", "Value", "Global-Default", "Age", "PreemptionPolicy"]
        );
        let types: Vec<&str> = cols.iter().map(|c| c["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["string", "integer", "boolean", "string", "string"]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "high");
        assert_eq!(cells[1], 1000);
        assert_eq!(cells[2], true);
        assert_eq!(cells[4], "Never");
    }

    // ── ConfigMap tests ───────────────────────────────────────────────────────

    #[test]
    fn build_table_for_configmaps_returns_data_count() {
        let cm = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "my-cm", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "data": {"key1": "v1", "key2": "v2"},
            "binaryData": {"bin1": "YQ=="}
        });

        let table = build_table("", "configmaps", vec![cm]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Data", "Age"],
            "kubectl get configmaps must show Name, Data count, Age"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], 3,
            "DATA must count keys in both data and binaryData so operators know total entries"
        );
    }

    // ── Secret tests ──────────────────────────────────────────────────────────

    #[test]
    fn build_table_for_secrets_returns_type_and_data_count() {
        let secret = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "my-secret", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "type": "kubernetes.io/tls",
            "data": {"tls.crt": "...", "tls.key": "..."}
        });

        let table = build_table("", "secrets", vec![secret]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Type", "Data", "Age"],
            "kubectl get secrets must show Name, Type, Data count, Age"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "kubernetes.io/tls",
            "TYPE must be secret type field"
        );
        assert_eq!(cells[2], 2, "DATA must count keys in data map");
    }

    // ── ServiceAccount tests ──────────────────────────────────────────────────

    #[test]
    fn build_table_for_serviceaccounts_returns_secrets_count() {
        let sa = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ServiceAccount",
            "metadata": {"name": "my-sa", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "secrets": [{"name": "my-sa-token-abc"}]
        });

        let table = build_table("", "serviceaccounts", vec![sa]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Secrets", "Age"],
            "kubectl get serviceaccounts must show Name, Secrets count, Age"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[1], 1, "SECRETS must count entries in secrets array");
    }

    // ── Job tests ─────────────────────────────────────────────────────────────

    #[test]
    fn build_table_for_jobs_returns_correct_columns_and_status() {
        let job = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "my-job", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"completions": 5},
            "status": {
                "startTime": "2020-01-01T00:00:00Z",
                "completionTime": "2020-01-01T00:05:00Z",
                "succeeded": 5
            }
        });

        let table = build_table("batch", "jobs", vec![job]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            ["Name", "Status", "Completions", "Duration", "Age"],
            "kubectl get jobs must show typed job columns"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-job");
        assert_eq!(
            cells[1], "Complete",
            "STATUS must be Complete when completionTime is set"
        );
        assert_eq!(
            cells[2], "5/5",
            "COMPLETIONS must be succeeded/spec.completions"
        );
        assert_eq!(
            cells[3], "5m",
            "DURATION must be delta between startTime and completionTime"
        );
    }

    #[test]
    fn job_running_status_when_active_nonzero() {
        let job = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "running-job", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"completions": 1},
            "status": {"startTime": "2020-01-01T00:00:00Z", "active": 1}
        });
        let table = build_table("batch", "jobs", vec![job]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "Running",
            "job with active > 0 and no completionTime must show Running"
        );
        assert_eq!(
            cells[3], "<none>",
            "DURATION must be <none> while job is running"
        );
    }

    // ── CronJob tests ─────────────────────────────────────────────────────────

    #[test]
    fn build_table_for_cronjobs_returns_correct_columns() {
        let cj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "my-cron", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "schedule": "0 * * * *",
                "timeZone": "UTC",
                "suspend": false
            },
            "status": {
                "active": [{"name": "job-1"}],
                "lastScheduleTime": "2020-01-01T00:00:00Z"
            }
        });

        let table = build_table("batch", "cronjobs", vec![cj]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Schedule",
                "Timezone",
                "Suspend",
                "Active",
                "Last Schedule",
                "Age"
            ],
            "kubectl get cronjobs must show typed cronjob columns"
        );
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "my-cron");
        assert_eq!(cells[1], "0 * * * *", "SCHEDULE must be spec.schedule");
        assert_eq!(cells[2], "UTC", "TIMEZONE must be spec.timeZone");
        assert_eq!(
            cells[3], "False",
            "SUSPEND must be False when spec.suspend=false"
        );
        assert_eq!(cells[4], 1, "ACTIVE must count status.active array entries");
    }

    #[test]
    fn cronjob_suspend_true_shows_true() {
        let cj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "paused-cron", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"schedule": "*/5 * * * *", "suspend": true},
            "status": {}
        });
        let table = build_table("batch", "cronjobs", vec![cj]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[3], "True",
            "suspended cronjob must show True so operators know it won't fire"
        );
        assert_eq!(cells[4], 0, "ACTIVE must be 0 when status.active is absent");
        assert_eq!(
            cells[5], "<none>",
            "LAST SCHEDULE must be <none> when lastScheduleTime is absent"
        );
    }

    #[test]
    fn deployment_containers_and_images_sorted_correctly() {
        let dep = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "d", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "replicas": 1,
                "selector": {"matchLabels": {}},
                "template": {
                    "spec": {
                        "containers": [
                            {"name": "web", "image": "nginx:latest"},
                            {"name": "sidecar", "image": "envoy:v1"}
                        ]
                    }
                }
            },
            "status": {}
        });
        let table = build_table("apps", "deployments", vec![dep]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        // containers keep declaration order (not sorted), images same
        assert_eq!(
            cells[5], "web,sidecar",
            "CONTAINERS must preserve container declaration order"
        );
        assert_eq!(
            cells[6], "nginx:latest,envoy:v1",
            "IMAGES must match container order so they correspond to the right container"
        );
    }

    // ── PersistentVolumeClaim tests ──────────────────────────────────────────
    // Storage triage (`kubectl get pvc`) relies on STATUS/CAPACITY/ACCESS MODES
    // being present; a regression here silently drops back to NAME+AGE only.

    #[test]
    fn build_table_for_pvcs_bound_shows_all_columns_from_status() {
        let pvc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": "data-mariadb-0", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "volumeName": "pvc-1234",
                "storageClassName": "csi-hostpath-sc",
                "resources": {"requests": {"storage": "10Gi"}}
            },
            "status": {
                "phase": "Bound",
                "accessModes": ["ReadWriteOnce"],
                "capacity": {"storage": "10Gi"}
            }
        });

        let table = build_table("", "persistentvolumeclaims", vec![pvc]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Status",
                "Volume",
                "Capacity",
                "Access Modes",
                "StorageClass",
                "VolumeAttributesClass",
                "Age",
                "VolumeMode"
            ],
            "kubectl get pvc must show the upstream column set, not just NAME/AGE"
        );
        assert_eq!(
            cols[8]["priority"], 1,
            "VolumeMode must be wide-only (priority 1) to match upstream `-o wide` behavior"
        );
        for (i, c) in cols.iter().enumerate().take(8) {
            assert_eq!(
                c["priority"], 0,
                "column {i} must render in plain `kubectl get pvc`"
            );
        }

        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "data-mariadb-0");
        assert_eq!(cells[1], "Bound", "STATUS must be status.phase");
        assert_eq!(cells[2], "pvc-1234", "VOLUME must be spec.volumeName");
        assert_eq!(
            cells[3], "10Gi",
            "CAPACITY must be status.capacity.storage once bound, not the request size"
        );
        assert_eq!(
            cells[4], "RWO",
            "ACCESS MODES must render the upstream short form (RWO), not the raw enum name"
        );
        assert_eq!(
            cells[5], "csi-hostpath-sc",
            "STORAGECLASS must be spec.storageClassName"
        );
        assert_eq!(cells[6], "<unset>");
        assert_eq!(cells[8], "<unset>");
    }

    #[test]
    fn build_table_for_pvcs_pending_hides_capacity_and_access_modes() {
        let pvc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": "unbound-pvc", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "storageClassName": "csi-hostpath-sc",
                "resources": {"requests": {"storage": "5Gi"}}
            },
            "status": {"phase": "Pending"}
        });

        let table = build_table("", "persistentvolumeclaims", vec![pvc]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[1], "Pending");
        assert_eq!(cells[2], "", "VOLUME must be blank before binding");
        assert_eq!(
            cells[3], "",
            "CAPACITY must stay blank pre-binding — showing the request size would mislead \
             an operator into thinking storage is already provisioned"
        );
        assert_eq!(cells[4], "", "ACCESS MODES must stay blank pre-binding");
    }

    #[test]
    fn pvc_terminating_status_overrides_phase() {
        let pvc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": "dying-pvc",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "deletionTimestamp": "2020-01-02T00:00:00Z"
            },
            "spec": {
                "volumeName": "pvc-1234",
                "storageClassName": "csi-hostpath-sc"
            },
            "status": { "phase": "Bound" }
        });

        let table = build_table("", "persistentvolumeclaims", vec![pvc]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "Terminating",
            "pvc with deletionTimestamp must show Terminating regardless of phase — \
             otherwise `kubectl get pvc` hides an in-progress delete from operators"
        );
    }

    #[test]
    fn pvc_storage_class_column_prefers_beta_annotation_over_spec_matching_upstream_1_36() {
        // Upstream 1.36 helper.GetPersistentVolumeClaimClass checks the legacy
        // `volume.beta.kubernetes.io/storage-class` annotation before spec.storageClassName.
        // If u7s regressed to spec-only precedence, `kubectl get pvc` would show the wrong
        // StorageClass for any claim still tagged with the (still-live) beta annotation.
        let annotation_and_spec = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": "legacy-pvc",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "annotations": {"volume.beta.kubernetes.io/storage-class": "beta-sc"}
            },
            "spec": {"storageClassName": "spec-sc"},
            "status": {}
        });
        let spec_only = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": "modern-pvc", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"storageClassName": "spec-sc"},
            "status": {}
        });
        let neither = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": "classless-pvc", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {},
            "status": {}
        });

        let table = build_table(
            "",
            "persistentvolumeclaims",
            vec![annotation_and_spec, spec_only, neither],
        );
        let rows = table["rows"].as_array().unwrap();
        assert_eq!(
            rows[0]["cells"][5], "beta-sc",
            "STORAGECLASS must prefer the beta annotation over spec.storageClassName"
        );
        assert_eq!(
            rows[1]["cells"][5], "spec-sc",
            "STORAGECLASS must fall back to spec.storageClassName when the annotation is absent"
        );
        assert_eq!(
            rows[2]["cells"][5], "",
            "STORAGECLASS must render blank when neither the annotation nor spec is set"
        );
    }

    // ── PersistentVolume tests ────────────────────────────────────────────────

    #[test]
    fn build_table_for_pvs_bound_shows_all_columns() {
        let pv = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {"name": "pvc-1234", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "capacity": {"storage": "10Gi"},
                "accessModes": ["ReadWriteOnce"],
                "persistentVolumeReclaimPolicy": "Delete",
                "claimRef": {"namespace": "default", "name": "data-mariadb-0"},
                "storageClassName": "csi-hostpath-sc"
            },
            "status": {"phase": "Bound"}
        });

        let table = build_table("", "persistentvolumes", vec![pv]);
        let cols = table["columnDefinitions"].as_array().unwrap();
        let col_names: Vec<&str> = cols.iter().map(|c| c["name"].as_str().unwrap()).collect();
        assert_eq!(
            col_names,
            [
                "Name",
                "Capacity",
                "Access Modes",
                "Reclaim Policy",
                "Status",
                "Claim",
                "StorageClass",
                "VolumeAttributesClass",
                "Reason",
                "Age",
                "VolumeMode"
            ],
            "kubectl get pv must show the upstream column set, not just NAME/AGE"
        );
        assert_eq!(
            cols[10]["priority"], 1,
            "VolumeMode must be wide-only (priority 1) to match upstream `-o wide` behavior"
        );

        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(cells[0], "pvc-1234");
        assert_eq!(cells[1], "10Gi", "CAPACITY must be spec.capacity.storage");
        assert_eq!(
            cells[2], "RWO",
            "ACCESS MODES must render the upstream short form (RWO), not the raw enum name"
        );
        assert_eq!(
            cells[3], "Delete",
            "RECLAIM POLICY must be spec.persistentVolumeReclaimPolicy"
        );
        assert_eq!(cells[4], "Bound", "STATUS must be status.phase");
        assert_eq!(
            cells[5], "default/data-mariadb-0",
            "CLAIM must render as namespace/name so operators can find the bound claim"
        );
        assert_eq!(
            cells[6], "csi-hostpath-sc",
            "STORAGECLASS must be spec.storageClassName"
        );
        assert_eq!(cells[7], "<unset>");
        assert_eq!(cells[8], "");
    }

    #[test]
    fn build_table_for_pvs_unbound_has_empty_claim_and_no_capacity_gate() {
        let pv = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {"name": "pv-standalone", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "capacity": {"storage": "1Gi"},
                "accessModes": ["ReadWriteOnce"],
                "persistentVolumeReclaimPolicy": "Retain"
            },
            "status": {"phase": "Available"}
        });

        let table = build_table("", "persistentvolumes", vec![pv]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[1], "1Gi",
            "PV CAPACITY is always spec.capacity.storage, unlike PVC which gates on binding"
        );
        assert_eq!(cells[4], "Available");
        assert_eq!(
            cells[5], "",
            "CLAIM must be blank when spec.claimRef is unset — no PVC bound yet"
        );
    }

    #[test]
    fn pv_terminating_status_overrides_phase() {
        let pv = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {
                "name": "dying-pv",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "deletionTimestamp": "2020-01-02T00:00:00Z"
            },
            "spec": {
                "capacity": {"storage": "10Gi"},
                "persistentVolumeReclaimPolicy": "Delete"
            },
            "status": { "phase": "Bound" }
        });

        let table = build_table("", "persistentvolumes", vec![pv]);
        let cells = table["rows"][0]["cells"].as_array().unwrap();
        assert_eq!(
            cells[4], "Terminating",
            "pv with deletionTimestamp must show Terminating regardless of phase — \
             otherwise `kubectl get pv` hides an in-progress delete from operators"
        );
    }

    #[test]
    fn pv_storage_class_column_prefers_beta_annotation_over_spec_matching_upstream_1_36() {
        // Upstream 1.36 helper.GetPersistentVolumeClass checks the legacy
        // `volume.beta.kubernetes.io/storage-class` annotation before spec.storageClassName.
        // If u7s regressed to spec-only precedence, `kubectl get pv` would show the wrong
        // StorageClass for any volume still tagged with the (still-live) beta annotation.
        let annotation_and_spec = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {
                "name": "legacy-pv",
                "creationTimestamp": "2020-01-01T00:00:00Z",
                "annotations": {"volume.beta.kubernetes.io/storage-class": "beta-sc"}
            },
            "spec": {"storageClassName": "spec-sc"},
            "status": {}
        });
        let spec_only = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {"name": "modern-pv", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"storageClassName": "spec-sc"},
            "status": {}
        });
        let neither = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": {"name": "classless-pv", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {},
            "status": {}
        });

        let table = build_table(
            "",
            "persistentvolumes",
            vec![annotation_and_spec, spec_only, neither],
        );
        let rows = table["rows"].as_array().unwrap();
        assert_eq!(
            rows[0]["cells"][6], "beta-sc",
            "STORAGECLASS must prefer the beta annotation over spec.storageClassName"
        );
        assert_eq!(
            rows[1]["cells"][6], "spec-sc",
            "STORAGECLASS must fall back to spec.storageClassName when the annotation is absent"
        );
        assert_eq!(
            rows[2]["cells"][6], "",
            "STORAGECLASS must render blank when neither the annotation nor spec is set"
        );
    }

    // table_accept_version must correctly parse the Table API version from the Accept header
    // so handlers know which of the accepted versions (v1, v1beta1) to echo, and can 406
    // anything else.
    #[test]
    fn table_accept_version_extracts_version() {
        assert_eq!(
            table_accept_version("application/json;as=Table;g=meta.k8s.io;v=v1"),
            Some("v1"),
            "v1 Table Accept must be recognised — kubectl get relies on v1 Table"
        );
        assert_eq!(
            table_accept_version(
                "application/json;as=Table;g=meta.k8s.io;v=v1beta1,application/json"
            ),
            Some("v1beta1"),
            "v1beta1 Table must be detected so handlers echo it back rather than always v1"
        );
        assert_eq!(
            table_accept_version("application/json;as=Table;g=meta.k8s.io;v=v1,application/json"),
            Some("v1"),
            "v1 Table with fallback must still be detected as v1"
        );
        assert_eq!(
            table_accept_version("application/json"),
            None,
            "plain JSON must not be treated as a Table request"
        );
        assert_eq!(
            table_accept_version(
                "application/json;as=PartialObjectMetadata;g=meta.k8s.io;v=v1,application/json"
            ),
            None,
            "PartialObjectMetadata must not be detected as Table"
        );
    }

    // table_accept_version must return Some("v1") when as=Table is present but no v= param,
    // so that we don't silently treat versionless requests as unsupported.
    #[test]
    fn table_accept_version_defaults_to_v1_when_no_version_param() {
        assert_eq!(
            table_accept_version("application/json;as=Table;g=meta.k8s.io"),
            Some("v1"),
            "as=Table without v= must default to v1 — some older clients omit the version"
        );
    }

    // is_supported_table_version is the single convergence point every handler's version
    // check calls; if it drifts (e.g. someone reverts v1beta1 support here) every handler
    // that calls it starts rejecting v1beta1 again, breaking kubectl and conformance clients
    // that still negotiate it.
    #[test]
    fn is_supported_table_version_accepts_v1_and_v1beta1_only() {
        assert!(is_supported_table_version("v1"));
        assert!(
            is_supported_table_version("v1beta1"),
            "upstream clients (and sig-api-machinery's Table conformance tests) still \
             negotiate v1beta1 Table — rejecting it breaks kubectl get -o wide and 3 \
             conformance specs"
        );
        assert!(
            !is_supported_table_version("v2"),
            "an unknown Table version must still 406 rather than silently downgrading"
        );
    }

    #[test]
    fn table_api_version_echoes_the_negotiated_version() {
        assert_eq!(
            table_api_version("application/json;as=Table;g=meta.k8s.io;v=v1beta1"),
            "meta.k8s.io/v1beta1",
            "a v1beta1 Table request must get back apiVersion=meta.k8s.io/v1beta1, not a \
             hardcoded v1 — a client that decodes into a versioned Table type checks this"
        );
        assert_eq!(
            table_api_version("application/json;as=Table;g=meta.k8s.io;v=v1"),
            "meta.k8s.io/v1"
        );
    }

    // finalize_table must attach the ListMeta fields the e2e chunking client reads
    // (table.ResourceVersion, table.Continue) — build_table alone never sets them, which is
    // exactly why "should return chunks of table results for list calls" and "should return
    // generic metadata details ... for nodes" failed even once v1beta1 stopped being rejected.
    #[test]
    fn finalize_table_sets_api_version_and_list_meta() {
        let pod = serde_json::json!({
            "metadata": {"name": "p1", "creationTimestamp": "2024-01-01T00:00:00Z"},
            "status": {}
        });
        let table = build_table("", "pods", vec![pod]);
        let finalized = finalize_table(
            table,
            "meta.k8s.io/v1beta1",
            Some("42"),
            Some("cont-token".to_string()),
        );
        assert_eq!(finalized["apiVersion"], "meta.k8s.io/v1beta1");
        assert_eq!(
            finalized["metadata"]["resourceVersion"], "42",
            "table.ResourceVersion must be non-empty or the chunking/nodes conformance tests \
             fail on `Expect(...).ToNot(BeEmpty())` even though the request itself succeeded"
        );
        assert_eq!(finalized["metadata"]["continue"], "cont-token");
        assert_eq!(
            finalized["rows"].as_array().unwrap().len(),
            1,
            "finalize_table must not drop or alter the rows/columns build_table produced"
        );
    }

    #[test]
    fn finalize_table_omits_metadata_when_no_list_meta_given() {
        let pod = serde_json::json!({
            "metadata": {"name": "p1", "creationTimestamp": "2024-01-01T00:00:00Z"},
            "status": {}
        });
        let table = build_table("", "pods", vec![pod]);
        let finalized = finalize_table(table, "meta.k8s.io/v1", None, None);
        assert!(
            finalized.get("metadata").is_none(),
            "a single-object GET Table has no list to paginate; adding an empty metadata \
             object would be a needless shape change from today's behavior"
        );
    }

    fn csr(name: &str, status: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "apiVersion": "certificates.k8s.io/v1",
            "kind": "CertificateSigningRequest",
            "metadata": {"name": name, "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"signerName": "kubernetes.io/kube-apiserver-client",
                     "username": "alice", "expirationSeconds": 3600},
            "status": status
        })
    }

    /// `kubectl get csr` prints exactly the Table's columns; without them operators lose the
    /// requestor/signer/condition view they use to triage pending requests.
    #[test]
    fn csr_table_has_upstream_columns_and_pending_approved_issued_denied_conditions() {
        let table = build_table(
            "certificates.k8s.io",
            "certificatesigningrequests",
            vec![
                csr("pending", serde_json::json!({})),
                csr(
                    "approved",
                    serde_json::json!({"conditions": [{"type": "Approved", "status": "True"}]}),
                ),
                csr(
                    "issued",
                    serde_json::json!({"certificate": "Y2VydA==",
                        "conditions": [{"type": "Approved", "status": "True"}]}),
                ),
                csr(
                    "denied",
                    serde_json::json!({"conditions": [
                        {"type": "Approved", "status": "True"},
                        {"type": "Denied", "status": "True"},
                        {"type": "Failed", "status": "True"}]}),
                ),
            ],
        );
        let names: Vec<_> = table["columnDefinitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "Name",
                "Age",
                "SignerName",
                "Requestor",
                "RequestedDuration",
                "Condition"
            ]
        );
        let cond: Vec<_> = table["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["cells"][5].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            cond,
            ["Pending", "Approved", "Approved,Issued", "Denied,Failed"]
        );
        let cells = &table["rows"][0]["cells"];
        assert_eq!(cells[0], "pending");
        assert_eq!(cells[2], "kubernetes.io/kube-apiserver-client");
        assert_eq!(cells[3], "alice");
        assert_eq!(cells[4], "60m");
    }

    #[test]
    fn csr_table_shows_none_when_signer_and_duration_are_unset() {
        let table = build_table(
            "certificates.k8s.io",
            "certificatesigningrequests",
            vec![serde_json::json!({"metadata": {"name": "x"}, "spec": {}})],
        );
        let cells = &table["rows"][0]["cells"];
        assert_eq!(cells[2], "<none>");
        assert_eq!(cells[4], "<none>");
    }

    #[test]
    fn human_duration_matches_apimachinery_so_requested_duration_reads_like_kubectl() {
        for (secs, want) in [
            (0, "0s"),
            (119, "119s"),
            (120, "2m"),
            (125, "2m5s"),
            (600, "10m"),
            (3600, "60m"),
            (10800, "3h"),
            (12600, "3h30m"),
            (86400, "24h"),
            (172800, "2d"),
            (180000, "2d2h"),
            (31_536_000, "365d"),
        ] {
            assert_eq!(human_duration(secs), want, "{secs}s");
        }
    }

    fn hpa_cells(spec: serde_json::Value, status: serde_json::Value) -> Vec<serde_json::Value> {
        let obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": spec,
            "status": status
        });
        let table = build_table("autoscaling", "horizontalpodautoscalers", vec![obj]);
        table["rows"][0]["cells"].as_array().unwrap().clone()
    }

    /// Without these columns `kubectl get hpa` shows only NAME/AGE, hiding the scale target,
    /// current vs target load and replica bounds an operator reads it for.
    #[test]
    fn hpa_table_has_upstream_columns_and_cells() {
        let obj = serde_json::json!({
            "metadata": {"name": "web", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {
                "scaleTargetRef": {"kind": "Deployment", "name": "web"},
                "minReplicas": 2, "maxReplicas": 10,
                "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                    "target": {"type": "Utilization", "averageUtilization": 50}}}]
            },
            "status": {"currentReplicas": 3, "currentMetrics": [{"type": "Resource",
                "resource": {"name": "cpu", "current": {"averageUtilization": 20}}}]}
        });
        let table = build_table("autoscaling", "horizontalpodautoscalers", vec![obj]);
        let names: Vec<&str> = table["columnDefinitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "Name",
                "Reference",
                "Targets",
                "MinPods",
                "MaxPods",
                "Replicas",
                "Age"
            ]
        );
        let cells = &table["rows"][0]["cells"];
        assert_eq!(cells[0], "web");
        assert_eq!(cells[1], "Deployment/web");
        assert_eq!(cells[2], "cpu: 20%/50%");
        assert_eq!(cells[3], "2");
        assert_eq!(cells[4], 10);
        assert_eq!(cells[5], 3);
    }

    /// TARGETS is how an operator sees whether metrics are flowing: a metric the controller has
    /// not reported must read `<unknown>`, an unset utilization target `<auto>`.
    #[test]
    fn hpa_targets_follow_upstream_formatting() {
        let none = hpa_cells(serde_json::json!({"maxReplicas": 5}), serde_json::json!({}));
        assert_eq!(none[2], "<none>");
        assert_eq!(none[3], "<unset>", "unset minReplicas prints <unset>");
        assert_eq!(none[5], 0);

        let unknown = hpa_cells(
            serde_json::json!({"metrics": [
                {"type": "Resource", "resource": {"name": "cpu", "target": {"type": "Utilization"}}},
                {"type": "Pods", "pods": {"target": {"averageValue": "100m"}}},
                {"type": "External", "external": {"target": {"averageValue": "5"}}},
                {"type": "Object", "object": {"target": {"value": "10"}}},
            ]}),
            serde_json::json!({}),
        );
        assert_eq!(
            unknown[2], "cpu: <unknown>/<auto>, <unknown>/100m + 2 more...",
            "at most two metrics are listed, the rest counted"
        );

        let avg = hpa_cells(
            serde_json::json!({"metrics": [
                {"type": "Resource", "resource": {"name": "memory", "target": {"averageValue": "1Gi"}}},
                {"type": "Object", "object": {"target": {"averageValue": "5"}}},
            ]}),
            serde_json::json!({"currentMetrics": [
                {"type": "Resource", "resource": {"name": "memory", "current": {"averageValue": "512Mi"}}},
                {"type": "Object", "object": {"current": {"averageValue": "3"}}},
            ]}),
        );
        assert_eq!(avg[2], "memory: 512Mi/1Gi, 3/5 (avg)");
    }

    /// An autoscaling/v1 HPA carries its CPU target in `targetCPUUtilizationPercentage`;
    /// upstream prints it as the cpu Resource metric, so a v1 `kubectl get hpa` must too.
    #[test]
    fn hpa_v1_cpu_target_prints_as_resource_metric() {
        let obj = serde_json::json!({
            "apiVersion": "autoscaling/v1",
            "metadata": {"name": "web", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"scaleTargetRef": {"kind": "Deployment", "name": "web"},
                     "maxReplicas": 4, "targetCPUUtilizationPercentage": 80},
            "status": {"currentReplicas": 1, "currentCPUUtilizationPercentage": 35}
        });
        let table = build_table("autoscaling", "horizontalpodautoscalers", vec![obj]);
        assert_eq!(table["rows"][0]["cells"][2], "cpu: 35%/80%");
    }

    fn apiservice_cells(
        spec: serde_json::Value,
        status: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let obj = serde_json::json!({
            "metadata": {"name": "v1beta1.metrics.k8s.io", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": spec,
            "status": status
        });
        let table = build_table("apiregistration.k8s.io", "apiservices", vec![obj]);
        table["rows"][0]["cells"].as_array().unwrap().clone()
    }

    /// `kubectl get apiservice` is the first stop when an aggregated API is down; SERVICE and
    /// AVAILABLE (with the failure reason) are what it exists to show.
    #[test]
    fn apiservice_table_shows_service_and_availability_like_upstream() {
        let obj = serde_json::json!({
            "metadata": {"name": "v1.", "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {}
        });
        let table = build_table("apiregistration.k8s.io", "apiservices", vec![obj]);
        let names: Vec<&str> = table["columnDefinitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["Name", "Service", "Available", "Age"]);
        assert_eq!(table["rows"][0]["cells"][1], "Local");
        assert_eq!(
            table["rows"][0]["cells"][2], "Unknown",
            "no Available condition yet reads Unknown"
        );

        let svc = serde_json::json!({"namespace": "kube-system", "name": "metrics-server"});
        let up = apiservice_cells(
            serde_json::json!({"service": svc}),
            serde_json::json!({"conditions": [{"type": "Available", "status": "True", "reason": "Passed"}]}),
        );
        assert_eq!(up[1], "kube-system/metrics-server");
        assert_eq!(up[2], "True", "reason is hidden when available");

        let down = apiservice_cells(
            serde_json::json!({"service": svc}),
            serde_json::json!({"conditions": [{"type": "Available", "status": "False", "reason": "MissingEndpoints"}]}),
        );
        assert_eq!(down[2], "False (MissingEndpoints)");

        let no_reason = apiservice_cells(
            serde_json::json!({"service": svc}),
            serde_json::json!({"conditions": [{"type": "Available", "status": "False"}]}),
        );
        assert_eq!(no_reason[2], "False");
    }
}
