use std::{
    fmt::Debug,
    path::{Path, PathBuf},
};

use csi_grpc::{self as csi, v1::Topology};
use serde::{Deserialize, de::IntoDeserializer};
use snafu::{OptionExt, ResultExt, Snafu};
use stackable_operator::{
    builder::meta::OwnerReferenceBuilder,
    crd::listener,
    k8s_openapi::api::core::v1::{Node, PersistentVolume, PersistentVolumeClaim, Pod, Volume},
    kube::{
        core::{DynamicObject, ObjectMeta},
        runtime::reflector::ObjectRef,
    },
};
use tonic::{Request, Response, Status};

use super::{ListenerSelector, ListenerVolumeContext, tonic_unimplemented};
use crate::{
    listener_controller::{
        ListenerMountedPodLabelError, ListenerPersistentVolumeLabelError,
        listener_mounted_pod_label, listener_persistent_volume_label,
    },
    utils::{address::node_primary_addresses, error::error_full_message},
};

const FIELD_MANAGER_SCOPE: &str = "volume";

pub const NODE_TOPOLOGY_LABEL_HOSTNAME: &str = "listeners.stackable.tech/hostname";

pub struct ListenerOperatorNode {
    pub client: stackable_operator::client::Client,
    pub node_name: String,
}

#[derive(Deserialize)]
struct ListenerNodeVolumeContext {
    #[serde(rename = "csi.storage.k8s.io/pod.namespace")]
    pod_namespace: String,
    #[serde(rename = "csi.storage.k8s.io/pod.name")]
    pod_name: String,
    #[serde(flatten)]
    common: ListenerVolumeContext,
}

#[derive(Snafu, Debug)]
#[snafu(module)]
enum PublishVolumeError {
    #[snafu(display("failed to decode volume context"))]
    DecodeVolumeContext { source: serde::de::value::Error },

    #[snafu(display("failed to get {obj}"))]
    GetObject {
        source: stackable_operator::client::Error,
        obj: ObjectRef<DynamicObject>,
    },

    #[snafu(display("PersistentVolume has no corresponding PersistentVolumeClaim"))]
    UnclaimedPv,

    #[snafu(display("failed to generate {listener}'s PersistentVolume selector"))]
    ListenerPvReference {
        source: ListenerPersistentVolumeLabelError,
        listener: ObjectRef<listener::v1alpha1::Listener>,
    },

    #[snafu(display("failed to generate {listener}'s pod selector"))]
    ListenerPodSelector {
        source: ListenerMountedPodLabelError,
        listener: ObjectRef<listener::v1alpha1::Listener>,
    },

    #[snafu(display("{listener} has no associated ListenerClass"))]
    ListenerHasNoClass {
        listener: ObjectRef<listener::v1alpha1::Listener>,
    },

    #[snafu(display("{pod} has not been scheduled to a node yet"))]
    PodHasNoNode { pod: ObjectRef<Pod> },

    #[snafu(display("failed to build Listener's owner reference"))]
    BuildListenerOwnerRef {
        source: stackable_operator::builder::meta::Error,
    },

    #[snafu(display("failed to apply {listener}"))]
    ApplyListener {
        source: stackable_operator::client::Error,
        listener: ObjectRef<listener::v1alpha1::Listener>,
    },

    #[snafu(display("failed to add listener label to {pv}"))]
    AddListenerLabelToPv {
        source: stackable_operator::client::Error,
        pv: ObjectRef<PersistentVolume>,
    },

    #[snafu(display("failed to add listener label to {pod}"))]
    AddListenerLabelToPod {
        source: stackable_operator::client::Error,
        pod: ObjectRef<Pod>,
    },

    #[snafu(display("listener has no addresses yet"))]
    NoAddresses,

    #[snafu(display("failed to create pod dir at {target_path:?}"))]
    CreatePodDir {
        source: std::io::Error,
        target_path: PathBuf,
    },

    #[snafu(display("failed to prepare pod dir at {target_path:?}"))]
    PreparePodDir {
        source: pod_dir::Error,
        target_path: PathBuf,
    },

    #[snafu(display("failed to write {pod_listeners} (also tried to create: {create_error})"))]
    WritePodListeners {
        source: stackable_operator::client::Error,
        create_error: stackable_operator::client::Error,
        pod_listeners: ObjectRef<listener::v1alpha1::PodListeners>,
    },

    #[snafu(display("failed to find Pod volume corresponding for {pvc}"))]
    FindPodVolumeForPvc {
        pvc: ObjectRef<PersistentVolumeClaim>,
    },
}

impl From<PublishVolumeError> for Status {
    fn from(err: PublishVolumeError) -> Self {
        let full_msg = error_full_message(&err);
        // Convert to an appropriate tonic::Status representation and include full error message
        match err {
            PublishVolumeError::DecodeVolumeContext { .. } => Status::invalid_argument(full_msg),
            PublishVolumeError::GetObject { .. } => Status::unavailable(full_msg),
            PublishVolumeError::UnclaimedPv => Status::unavailable(full_msg),
            PublishVolumeError::PodHasNoNode { .. } => Status::unavailable(full_msg),
            PublishVolumeError::ListenerPvReference { .. } => Status::failed_precondition(full_msg),
            PublishVolumeError::ListenerPodSelector { .. } => Status::failed_precondition(full_msg),
            PublishVolumeError::ListenerHasNoClass { .. } => Status::failed_precondition(full_msg),
            PublishVolumeError::BuildListenerOwnerRef { .. } => Status::unavailable(full_msg),
            PublishVolumeError::ApplyListener { .. } => Status::unavailable(full_msg),
            PublishVolumeError::AddListenerLabelToPv { .. } => Status::unavailable(full_msg),
            PublishVolumeError::AddListenerLabelToPod { .. } => Status::unavailable(full_msg),
            PublishVolumeError::NoAddresses => Status::unavailable(full_msg),
            PublishVolumeError::CreatePodDir { .. } => Status::internal(full_msg),
            PublishVolumeError::PreparePodDir { .. } => Status::internal(full_msg),
            PublishVolumeError::WritePodListeners { .. } => Status::unavailable(full_msg),
            PublishVolumeError::FindPodVolumeForPvc { .. } => Status::failed_precondition(full_msg),
        }
    }
}

#[derive(Snafu, Debug)]
#[snafu(module)]
enum UnpublishVolumeError {
    #[snafu(display("failed to clean up volume data at {path:?}"))]
    CleanupData {
        source: std::io::Error,
        path: PathBuf,
    },
}

impl From<UnpublishVolumeError> for Status {
    fn from(err: UnpublishVolumeError) -> Self {
        let full_msg = error_full_message(&err);
        // Convert to an appropriate tonic::Status representation and include full error message
        match err {
            UnpublishVolumeError::CleanupData { .. } => Status::internal(full_msg),
        }
    }
}

#[tonic::async_trait]
impl csi::v1::node_server::Node for ListenerOperatorNode {
    async fn node_get_info(
        &self,
        _request: Request<csi::v1::NodeGetInfoRequest>,
    ) -> Result<Response<csi::v1::NodeGetInfoResponse>, Status> {
        Ok(Response::new(csi::v1::NodeGetInfoResponse {
            node_id: self.node_name.clone(),
            max_volumes_per_node: i64::MAX,
            accessible_topology: Some(Topology {
                segments: [(
                    NODE_TOPOLOGY_LABEL_HOSTNAME.to_string(),
                    self.node_name.clone(),
                )]
                .into(),
            }),
        }))
    }

    async fn node_get_capabilities(
        &self,
        _request: Request<csi::v1::NodeGetCapabilitiesRequest>,
    ) -> Result<Response<csi::v1::NodeGetCapabilitiesResponse>, Status> {
        Ok(Response::new(csi::v1::NodeGetCapabilitiesResponse {
            capabilities: Vec::new(),
        }))
    }

    async fn node_publish_volume(
        &self,
        request: Request<csi::v1::NodePublishVolumeRequest>,
    ) -> Result<Response<csi::v1::NodePublishVolumeResponse>, Status> {
        use publish_volume_error::*;

        let request = request.into_inner();
        let ListenerNodeVolumeContext {
            pod_namespace: ns,
            pod_name,
            common: ListenerVolumeContext { listener_selector },
        } = ListenerNodeVolumeContext::deserialize(request.volume_context.into_deserializer())
            .context(DecodeVolumeContextSnafu)?;
        let pv_name = &request.volume_id;

        let pv = self
            .client
            .get::<PersistentVolume>(pv_name, &())
            .await
            .with_context(|_| GetObjectSnafu {
                obj: {
                    let obj = ObjectRef::<PersistentVolume>::new(pv_name);
                    obj.erase()
                },
            })?;
        let pvc_name = pv
            .spec
            .as_ref()
            .and_then(|pv_spec| pv_spec.claim_ref.as_ref()?.name.as_deref())
            .context(UnclaimedPvSnafu)?;
        let pvc = self
            .client
            .get::<PersistentVolumeClaim>(pvc_name, &ns)
            .await
            .with_context(|_| GetObjectSnafu {
                obj: { ObjectRef::<PersistentVolumeClaim>::new(pvc_name).erase() },
            })?;

        let pod = self
            .client
            .get::<Pod>(&pod_name, &ns)
            .await
            .with_context(|_| GetObjectSnafu {
                obj: { ObjectRef::<Pod>::new(&pod_name).erase() },
            })?;

        let listener = match listener_selector {
            ListenerSelector::Listener(listener_name) => self
                .client
                .get::<listener::v1alpha1::Listener>(&listener_name, &ns)
                .await
                .with_context(|_| GetObjectSnafu {
                    obj: {
                        ObjectRef::<listener::v1alpha1::Listener>::new(&listener_name)
                            .within(&ns)
                            .erase()
                    },
                })?,
            ListenerSelector::ListenerClass(listener_class_name) => {
                let listener = listener::v1alpha1::Listener {
                    metadata: ObjectMeta {
                        namespace: Some(ns.clone()),
                        name: Some(pvc_name.to_string()),
                        owner_references: Some(vec![
                            OwnerReferenceBuilder::new()
                                .initialize_from_resource(&pv)
                                .build()
                                .context(BuildListenerOwnerRefSnafu)?,
                        ]),
                        // Propagate the labels from the PVC to the Listener object, so it can be found easier, e.g. to
                        // determine the endpoints of stacklets.
                        labels: pvc.metadata.labels,
                        ..Default::default()
                    },
                    spec: listener::v1alpha1::ListenerSpec {
                        class_name: Some(listener_class_name),
                        ports: Some(
                            pod.spec
                                .iter()
                                .flat_map(|ps| &ps.containers)
                                .flat_map(|ctr| &ctr.ports)
                                .flatten()
                                .map(|port| listener::v1alpha1::ListenerPort {
                                    name: port
                                        .name
                                        .clone()
                                        .unwrap_or_else(|| format!("port-{}", port.container_port)),
                                    protocol: port.protocol.clone(),
                                    port: port.container_port,
                                })
                                .collect(),
                        ),
                        publish_not_ready_addresses: Some(true),
                        ..Default::default()
                    },
                    status: None,
                };
                self.client
                    .apply_patch(FIELD_MANAGER_SCOPE, &listener, &listener)
                    .await
                    .with_context(|_| ApplyListenerSnafu {
                        listener: ObjectRef::from_obj(&listener),
                    })?
            }
        };

        // Add listener label to PV, allowing traffic to be directed based on reservations, rather than which replicas are *currently* active.
        // See https://github.com/stackabletech/listener-operator/issues/220
        self.client
            .apply_patch(
                FIELD_MANAGER_SCOPE,
                &pv,
                &PersistentVolume {
                    metadata: ObjectMeta {
                        labels: Some(listener_persistent_volume_label(&listener).context(
                            ListenerPvReferenceSnafu {
                                listener: ObjectRef::from_obj(&listener),
                            },
                        )?),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .with_context(|_| AddListenerLabelToPvSnafu {
                pv: ObjectRef::from_obj(&pv),
            })?;

        // Add listener label to pod so that traffic can be directed to it
        self.client
            // IMPORTANT
            // Use a merge patch rather than an apply so that we don't delete labels added by other listener volumes.
            // Volumes aren't hot-swappable anyway, and all labels will be removed when the pod is deleted.
            .merge_patch(
                &pod,
                &Pod {
                    metadata: ObjectMeta {
                        labels: Some(
                            [listener_mounted_pod_label(&listener).context(
                                ListenerPodSelectorSnafu {
                                    listener: ObjectRef::from_obj(&listener),
                                },
                            )?]
                            .into(),
                        ),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await
            .with_context(|_| AddListenerLabelToPodSnafu {
                pod: ObjectRef::from_obj(&pod),
            })?;

        let listener_addrs =
            local_listener_addresses_for_pod(&self.client, &listener, &pod).await?;
        if listener_addrs.is_empty() {
            NoAddressesSnafu.fail()?
        }
        publish_pod_listener(
            &self.client,
            &pod,
            &pod_name,
            pvc_name,
            &listener,
            &listener_addrs,
        )
        .await?;

        let target_path = PathBuf::from(request.target_path);
        self.prepare_listener_dir(&target_path).await?;

        // TODO (@Techassi): This code is structured very differently. We should instead aim for a
        // similar approach like in secret operator. Also, this weird mix of async and non-async
        // code feels very off.
        // TODO (@Techassi): The fs code should be abstracted in a better way and in a single place.
        // I recently learned that cap-std was moved out of the ByteCodeAlliance's org on GitHub and
        // is now minimally maintained (and probably soon archived) by a maintainer working for
        // BCA. Ideally, we should write our cap-std-esque library with async (tokio) support.
        let result = {
            let target_path = target_path.clone();
            tokio::task::spawn_blocking(move || {
                pod_dir::write_listener_info_to_pod_dir(&target_path, &listener_addrs)
            })
            .await
            .expect("write_listener_info_to_pod_dir task unexpectedly failed to join")
        };

        result.context(PreparePodDirSnafu { target_path })?;
        Ok(Response::new(csi::v1::NodePublishVolumeResponse {}))
    }

    async fn node_unpublish_volume(
        &self,
        request: Request<csi::v1::NodeUnpublishVolumeRequest>,
    ) -> Result<Response<csi::v1::NodeUnpublishVolumeResponse>, Status> {
        let request = request.into_inner();
        let path = PathBuf::from(request.target_path);
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // already deleted => nothing to do
            }
            Err(err) => Err(err).context(unpublish_volume_error::CleanupDataSnafu { path })?,
        }
        Ok(Response::new(csi::v1::NodeUnpublishVolumeResponse {}))
    }

    async fn node_stage_volume(
        &self,
        _request: Request<csi::v1::NodeStageVolumeRequest>,
    ) -> Result<Response<csi::v1::NodeStageVolumeResponse>, Status> {
        tonic_unimplemented()
    }

    async fn node_unstage_volume(
        &self,
        _request: Request<csi::v1::NodeUnstageVolumeRequest>,
    ) -> Result<Response<csi::v1::NodeUnstageVolumeResponse>, Status> {
        tonic_unimplemented()
    }

    async fn node_get_volume_stats(
        &self,
        _request: Request<csi::v1::NodeGetVolumeStatsRequest>,
    ) -> Result<Response<csi::v1::NodeGetVolumeStatsResponse>, Status> {
        tonic_unimplemented()
    }

    async fn node_expand_volume(
        &self,
        _request: Request<csi::v1::NodeExpandVolumeRequest>,
    ) -> Result<Response<csi::v1::NodeExpandVolumeResponse>, Status> {
        tonic_unimplemented()
    }
}

impl ListenerOperatorNode {
    async fn prepare_listener_dir(&self, target_path: &Path) -> Result<(), PublishVolumeError> {
        match tokio::fs::create_dir(target_path).await {
            Ok(_) => {}
            Err(err) => match err.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    tracing::warn!(volume.path = %target_path.display(), "Tried to create volume path that already exists");
                }
                _ => {
                    return Err(err)
                        .context(publish_volume_error::CreatePodDirSnafu { target_path });
                }
            },
        }
        Ok(())
    }
}

/// Get a list of as-local-as-possible listener addresses for a given pod.
///
/// We prefer calculating a per-node address, to ensure that the address at least tries to
/// connect to the pod in question.
///
/// CSI providers also can't rely on `ingress_addresses` being set yet, since the pod won't have an IP address yet
/// (and so can't be found in `Endpoints`).
async fn local_listener_addresses_for_pod(
    client: &stackable_operator::client::Client,
    listener: &listener::v1alpha1::Listener,
    pod: &Pod,
) -> Result<Vec<listener::v1alpha1::ListenerIngress>, PublishVolumeError> {
    use publish_volume_error::*;

    if let Some(node_ports) = listener
        .status
        .as_ref()
        .and_then(|status| status.node_ports.clone())
    {
        let node_name = pod
            .spec
            .as_ref()
            .and_then(|s| s.node_name.as_deref())
            .with_context(|| PodHasNoNodeSnafu {
                pod: ObjectRef::from_obj(pod),
            })?;
        let node = client
            .get::<Node>(node_name, &())
            .await
            .with_context(|_| GetObjectSnafu {
                obj: ObjectRef::<Node>::new(node_name).erase(),
            })?;
        let listener_class_name =
            listener
                .spec
                .class_name
                .as_deref()
                .with_context(|| ListenerHasNoClassSnafu {
                    listener: ObjectRef::from_obj(listener),
                })?;
        let listener_class = client
            .get::<listener::v1alpha1::ListenerClass>(listener_class_name, &())
            .await
            .with_context(|_| GetObjectSnafu {
                obj: ObjectRef::<listener::v1alpha1::ListenerClass>::new(listener_class_name)
                    .erase(),
            })?;

        Ok(node_primary_addresses(&node)
            .pick(listener_class.spec.resolve_preferred_address_type())
            .map(
                |(address, address_type)| listener::v1alpha1::ListenerIngress {
                    // nodes: Some(vec![node_name.to_string()]),
                    address: address.to_string(),
                    address_type,
                    ports: node_ports,
                },
            )
            .into_iter()
            .collect())
    } else {
        Ok(listener
            .status
            .as_ref()
            .and_then(|s| s.ingress_addresses.as_ref())
            .cloned()
            .unwrap_or_default())
    }
}

/// Publish listener into a [`listener::v1alpha1::PodListeners`] Kubernetes object.
async fn publish_pod_listener(
    client: &stackable_operator::client::Client,
    pod: &Pod,
    pod_name: &str,
    pvc_name: &str,
    listener: &listener::v1alpha1::Listener,
    listener_addresses: &[listener::v1alpha1::ListenerIngress],
) -> Result<(), PublishVolumeError> {
    use publish_volume_error::*;
    let listener_pod_volume = pod
        .spec
        .as_ref()
        .and_then(|ps| {
            ps.volumes.as_ref()?.iter().find(|volume| match volume {
                Volume {
                    persistent_volume_claim: Some(v),
                    ..
                } => pvc_name == v.claim_name,
                Volume {
                    ephemeral: Some(_),
                    name: v_name,
                    ..
                } => pvc_name == format!("{pod_name}-{v_name}"),
                _ => false,
            })
        })
        .with_context(|| FindPodVolumeForPvcSnafu {
            pvc: ObjectRef::<PersistentVolumeClaim>::new(pvc_name),
        })?;
    let pod_listeners = listener::v1alpha1::PodListeners {
        metadata: ObjectMeta {
            name: pod.metadata.uid.as_deref().map(|uid| format!("pod-{uid}")),
            namespace: pod.metadata.namespace.clone(),
            owner_references: Some(vec![
                OwnerReferenceBuilder::new()
                    .initialize_from_resource(pod)
                    .build()
                    .context(BuildListenerOwnerRefSnafu)?,
            ]),
            ..Default::default()
        },
        spec: listener::v1alpha1::PodListenersSpec {
            listeners: [(
                listener_pod_volume.name.clone(),
                listener::v1alpha1::PodListener {
                    scope: if listener
                        .status
                        .as_ref()
                        .and_then(|s| s.node_ports.as_ref())
                        .is_some()
                    {
                        listener::v1alpha1::PodListenerScope::Node
                    } else {
                        listener::v1alpha1::PodListenerScope::Cluster
                    },
                    ingress_addresses: Some(listener_addresses.to_vec()),
                },
            )]
            .into(),
        },
    };
    // IMPORTANT
    // Use a merge patch rather than apply to avoid removing other volumes.
    // Merge doesn't create the object if missing, so try that first.
    if let Err(create_error) = client.create(&pod_listeners).await {
        client
            .merge_patch(&pod_listeners, &pod_listeners)
            .await
            .context(WritePodListenersSnafu {
                create_error,
                pod_listeners: ObjectRef::from_obj(&pod_listeners),
            })?;
    }
    Ok(())
}

mod pod_dir {
    use std::{
        ffi::OsStr,
        fs::File,
        io::Write as _,
        os::{
            fd::{AsFd, BorrowedFd, OwnedFd},
            unix::ffi::OsStrExt as _,
        },
        path::{Path, PathBuf},
    };

    use rustix::{
        fs::{
            AtFlags, CWD, FileType, Mode, OFlags, fstat, mkdirat, openat, readlinkat, symlinkat,
            unlinkat,
        },
        io::Errno,
    };
    use snafu::{OptionExt, ResultExt, Snafu, ensure};
    use stackable_operator::crd::listener;

    const ADDRESSES_DIR_NAME: &str = "addresses";
    const PORTS_DIR_NAME: &str = "ports";
    const ADDRESS_FILE_NAME: &str = "address";
    const DEFAULT_ADDRESS_LINK_NAME: &str = "default-address";

    #[derive(Snafu, Debug)]
    pub enum Error {
        #[snafu(display("failed to open file at {path:?}"))]
        OpenFile {
            source: std::io::Error,
            path: PathBuf,
        },

        #[snafu(display("failed to query file metadata for {path:?}"))]
        QueryFileMetadata {
            source: std::io::Error,
            path: PathBuf,
        },

        #[snafu(display("file {path:?} exists but is not a regular file"))]
        NotRegularFile { path: PathBuf },

        #[snafu(display("failed to write contents to file at {path:?}"))]
        WriteFileContents {
            source: std::io::Error,
            path: PathBuf,
        },

        #[snafu(display("listener has no address yet"))]
        NoDefaultAddress,

        #[snafu(display("default address folder is outside of the volume root"))]
        DefaultAddrIsOutsideRoot { source: std::path::StripPrefixError },

        #[snafu(display("failed to open directory at {path:?}"))]
        OpenDirectory {
            source: std::io::Error,
            path: PathBuf,
        },

        #[snafu(display("failed to create parent dir at {path:?}"))]
        CreateDirectory {
            source: std::io::Error,
            path: PathBuf,
        },

        #[snafu(display("failed to create default address symlink"))]
        CreateDefaultAddrSymlink { source: std::io::Error },

        #[snafu(display("{name:?} is not a plain file or directory name"))]
        InvalidName { name: PathBuf },
    }

    pub fn write_listener_info_to_pod_dir(
        target_path: &Path,
        listener_addrs: &[listener::v1alpha1::ListenerIngress],
    ) -> Result<(), Error> {
        let (root_dir_fd, mut addrs_dir_path) = open_root_dir(target_path)?;
        let addrs_dir_fd = create_dir(
            root_dir_fd.as_fd(),
            &mut addrs_dir_path,
            OsStr::new(ADDRESSES_DIR_NAME),
        )?;

        let mut default_addr_dir = None;
        for addr in listener_addrs {
            let mut addr_dir_path = addrs_dir_path.clone();
            let addr_dir_fd = create_dir(
                addrs_dir_fd.as_fd(),
                &mut addr_dir_path,
                OsStr::new(&addr.address),
            )?;

            let mut ports_dir_path = addr_dir_path.clone();
            let ports_dir_fd = create_dir(
                addr_dir_fd.as_fd(),
                &mut ports_dir_path,
                OsStr::new(PORTS_DIR_NAME),
            )?;

            write_file(
                addr_dir_fd.as_fd(),
                &addr_dir_path,
                ADDRESS_FILE_NAME,
                addr.address.as_bytes(),
            )?;

            for (port_name, port_number) in &addr.ports {
                write_file(
                    ports_dir_fd.as_fd(),
                    &ports_dir_path,
                    port_name,
                    port_number.to_string().as_bytes(),
                )?;
            }

            default_addr_dir.get_or_insert(addr_dir_path);
        }

        let relative_default_addr_dir = default_addr_dir
            .context(NoDefaultAddressSnafu)?
            .strip_prefix(target_path)
            .context(DefaultAddrIsOutsideRootSnafu)?
            .to_owned();

        // Check if the symlink needs to be updated
        let current_link_target =
            readlinkat(root_dir_fd.as_fd(), DEFAULT_ADDRESS_LINK_NAME, Vec::new())
                .ok()
                .map(|target| PathBuf::from(OsStr::from_bytes(target.as_bytes())));

        if current_link_target.as_deref() != Some(relative_default_addr_dir.as_path()) {
            // Remove any existing symlink because `symlinkat` fails if it already exists.
            // This happens if the node was restarted. The pod then restarts with the same UID and
            // the pre-populated volume.
            let _ = unlinkat(
                root_dir_fd.as_fd(),
                DEFAULT_ADDRESS_LINK_NAME,
                AtFlags::empty(),
            );
            symlinkat(
                relative_default_addr_dir,
                root_dir_fd.as_fd(),
                DEFAULT_ADDRESS_LINK_NAME,
            )
            .map_err(std::io::Error::from)
            .context(CreateDefaultAddrSymlinkSnafu)?;
        }

        Ok(())
    }

    fn directory_open_flags() -> OFlags {
        // RDONLY: a directory can only be opened read-only, and the descriptor is only used as the
        //         base for the next `openat`/`mkdirat`.
        // DIRECTORY: fail if the entry is not a directory.
        // NOFOLLOW: fail if the entry is a symlink instead of following it.
        // CLOEXEC: do not leak the descriptor into child processes.
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
    }

    fn open_root_dir(target_path: &Path) -> Result<(OwnedFd, PathBuf), Error> {
        let directory_flags = directory_open_flags();
        let path = target_path.to_path_buf();
        let directory_fd = openat(CWD, target_path, directory_flags, Mode::empty())
            .map_err(std::io::Error::from)
            .context(OpenDirectorySnafu { path: &path })?;

        Ok((directory_fd, path))
    }

    /// Listener addresses and port names come from the Listener status. A `/`, `.` or `..` in
    /// them would let `openat` and `mkdirat` resolve outside of the volume.
    fn ensure_plain_name(name: &OsStr) -> Result<(), Error> {
        let bytes = name.as_bytes();
        let is_plain =
            !bytes.is_empty() && bytes != b"." && bytes != b".." && !bytes.contains(&b'/');
        ensure!(is_plain, InvalidNameSnafu { name });
        Ok(())
    }

    fn create_dir(
        parent_directory_fd: BorrowedFd<'_>,
        parent_directory_path: &mut PathBuf,
        component: &OsStr,
    ) -> Result<OwnedFd, Error> {
        ensure_plain_name(component)?;
        let directory_flags = directory_open_flags();
        parent_directory_path.push(component);

        // Directories need the execute bit to be entered, so this is 0o750 rather than the 0o640
        // of the files.
        // FIXME (@Techassi): The mode reflects the current permissions (as of 2026-11-17), but
        // eventually we want to have 550.
        match mkdirat(parent_directory_fd, component, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => {
                return Err(std::io::Error::from(err)).with_context(|_| CreateDirectorySnafu {
                    path: parent_directory_path.clone(),
                });
            }
        }
        openat(
            parent_directory_fd,
            component,
            directory_flags,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)
        .context(OpenDirectorySnafu {
            path: &parent_directory_path,
        })
    }

    fn write_file(
        directory_fd: BorrowedFd,
        directory_path: &Path,
        file_name: &str,
        contents: &[u8],
    ) -> Result<(), Error> {
        ensure_plain_name(OsStr::new(file_name))?;
        let path = directory_path.join(file_name);

        let file = openat(
            directory_fd,
            file_name,
            OFlags::WRONLY
            | OFlags::CREATE
            // A repeated publish rewrites existing files, and regenerated keys and certificates
            // vary in length, so a shorter file would keep trailing bytes of the previous one.
            | OFlags::TRUNC
            // Fail on a symlink instead of writing to its target.
            | OFlags::NOFOLLOW
            // Opening a FIFO would otherwise block until a reader appears. With it the open fails
            // if there is no reader, and the type check below rejects a FIFO that has one.
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC,
            // User: root/secret-operator
            // Group: Controlled by Pod.securityContext.fsGroup, the actual application
            // (when running as unprivileged user)
            // FIXME (@Techassi): The mode reflects the current permissions (as of 2026-11-17), but
            // eventually we want to have 440.
            Mode::from_raw_mode(0o644),
        )
        .map_err(std::io::Error::from)
        .context(OpenFileSnafu { path: &path })?;

        let file_type = fstat(&file)
            .map(|stat| FileType::from_raw_mode(stat.st_mode))
            .map_err(std::io::Error::from)
            .context(QueryFileMetadataSnafu { path: &path })?;

        ensure!(
            file_type == FileType::RegularFile,
            NotRegularFileSnafu { path }
        );

        File::from(file)
            .write_all(contents)
            .context(WriteFileContentsSnafu { path })
    }

    #[cfg(test)]
    mod tests {
        use std::{assert_matches, collections::BTreeMap};

        use super::*;

        fn ingress(address: &str, port_name: &str) -> listener::v1alpha1::ListenerIngress {
            listener::v1alpha1::ListenerIngress {
                address: address.to_owned(),
                address_type: listener::v1alpha1::AddressType::Hostname,
                ports: BTreeMap::from([(port_name.to_owned(), 1234)]),
            }
        }

        /// Runs the write with `target_path` four levels below the temp dir, so `..` names have
        /// room to escape the volume without leaving the temp dir.
        fn write_into_nested_target(
            temp_dir: &Path,
            addr: listener::v1alpha1::ListenerIngress,
        ) -> Result<(), Error> {
            let target_path = temp_dir.join("pods/uid/volume/mount");
            std::fs::create_dir_all(&target_path).unwrap();
            write_listener_info_to_pod_dir(&target_path, &[addr])
        }

        #[test]
        fn regular_listener_info_is_written() {
            let temp_dir = tempfile::tempdir().expect("temporary directory can be created");
            write_into_nested_target(temp_dir.path(), ingress("10.0.0.1", "http")).unwrap();

            let addr_dir = temp_dir
                .path()
                .join("pods/uid/volume/mount/addresses/10.0.0.1");
            assert_eq!(
                std::fs::read_to_string(addr_dir.join("address")).unwrap(),
                "10.0.0.1"
            );
            assert_eq!(
                std::fs::read_to_string(addr_dir.join("ports/http")).unwrap(),
                "1234"
            );
            assert_eq!(
                std::fs::read_to_string(
                    temp_dir
                        .path()
                        .join("pods/uid/volume/mount/default-address/address")
                )
                .unwrap(),
                "10.0.0.1"
            );
        }

        #[test]
        fn address_cannot_escape_the_volume() {
            let temp_dir = tempfile::tempdir().expect("temporary directory can be created");
            let result =
                write_into_nested_target(temp_dir.path(), ingress("../../../../../x", "http"));

            assert_matches!(result, Err(Error::InvalidName { .. }));
            assert!(!temp_dir.path().join("x").exists());
        }

        #[test]
        fn port_name_cannot_escape_the_volume() {
            let temp_dir = tempfile::tempdir().expect("temporary directory can be created");
            let result = write_into_nested_target(
                temp_dir.path(),
                ingress("10.0.0.1", "../../../../../../../y"),
            );

            assert_matches!(result, Err(Error::InvalidName { .. }));
            assert!(!temp_dir.path().join("y").exists());
        }

        #[test]
        fn plain_names_are_accepted() {
            for name in [
                "http",
                "10.0.0.1",
                "fe80::1",
                "my-host.example.com",
                "a..b",
                "..a",
            ] {
                assert!(ensure_plain_name(OsStr::new(name)).is_ok(), "{name}");
            }
        }

        #[test]
        fn names_escaping_the_directory_are_rejected() {
            for name in [
                "",
                ".",
                "..",
                "/",
                "/etc/passwd",
                "../x",
                "a/../b",
                "a/b",
                "a/",
                "a/.",
                "./a",
            ] {
                assert!(ensure_plain_name(OsStr::new(name)).is_err(), "{name}");
            }
        }
    }
}
