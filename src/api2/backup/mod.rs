//! Backup protocol (HTTP2 upgrade)

use anyhow::{Context, Error, bail, format_err};
use futures::*;
use hex::FromHex;
use hyper::header::{CONNECTION, HeaderValue, UPGRADE};
use hyper::http::request::Parts;
use hyper::{Request, Response, StatusCode, body::Incoming};
use hyper_util::service::TowerToHyperService;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use proxmox_http::Body;
use proxmox_rest_server::{H2Service, WorkerTask};
use proxmox_router::{
    ApiHandler, ApiMethod, ApiResponseFuture, Permission, Router, RpcEnvironment, SubdirMap,
};
use proxmox_router::{http_err, list_subdirs_api_method};
use proxmox_schema::*;
use proxmox_sortable_macro::sortable;
use proxmox_worker_task::WorkerTaskContext;

use pbs_api_types::{
    ArchiveType, Authid, BACKUP_ARCHIVE_NAME_SCHEMA, BACKUP_ID_SCHEMA, BACKUP_NAMESPACE_SCHEMA,
    BACKUP_TIME_SCHEMA, BACKUP_TYPE_SCHEMA, BackupArchiveName, BackupNamespace, BackupType,
    CHUNK_DIGEST_SCHEMA, DATASTORE_SCHEMA, Operation, PRIV_DATASTORE_BACKUP, VerifyState,
};
use pbs_config::CachedUserInfo;
use pbs_datastore::fixed_index::FIXED_CHUNK_SIZE;
use pbs_datastore::index::IndexFile;
use pbs_datastore::{DataStore, PROXMOX_BACKUP_PROTOCOL_ID_V1};
use pbs_tools::json::{required_array_param, required_integer_param, required_string_param};

use crate::api2::ExecInheritLogContext;

mod environment;
use environment::*;

mod upload_chunk;
use upload_chunk::*;

pub const ROUTER: Router = Router::new().upgrade(&API_METHOD_UPGRADE_BACKUP);

#[sortable]
pub const API_METHOD_UPGRADE_BACKUP: ApiMethod = ApiMethod::new(
    &ApiHandler::AsyncHttp(&upgrade_to_backup_protocol),
    &ObjectSchema::new(
        concat!("Upgraded to backup protocol ('", PROXMOX_BACKUP_PROTOCOL_ID_V1!(), "')."),
        &sorted!([
            ("store", false, &DATASTORE_SCHEMA),
            ("ns", true, &BACKUP_NAMESPACE_SCHEMA),
            ("backup-type", false, &BACKUP_TYPE_SCHEMA),
            ("backup-id", false, &BACKUP_ID_SCHEMA),
            ("backup-time", false, &BACKUP_TIME_SCHEMA),
            ("debug", true, &BooleanSchema::new("Enable verbose debug logging.").schema()),
            ("benchmark", true, &BooleanSchema::new("Job is a benchmark (do not keep data).").schema()),
            ("no-cache", true, &BooleanSchema::new("Disable local datastore cache for network storages").schema()),
            ("pbsx-resume", true, &BooleanSchema::new("Enable PBS-X document backup checkpoints.").schema()),
            ("pbsx-resume-discard", true, &BooleanSchema::new("Authorize discarding this incomplete checkpoint without loading its data.").schema()),
        ]),
    )
).access(
    // Note: parameter 'store' is no uri parameter, so we need to test inside function body
    Some("Requires on /datastore/{store}[/{namespace}] DATASTORE_BACKUP and being the owner of the group"),
    &Permission::Anybody
);

pub(crate) fn optional_ns_param(param: &Value) -> Result<BackupNamespace, Error> {
    match param.get("ns") {
        Some(Value::String(ns)) => ns.parse(),
        None => Ok(BackupNamespace::root()),
        _ => bail!("invalid ns parameter"),
    }
}

fn require_discard_target(path: &std::path::Path) -> Result<(), Error> {
    if !path.try_exists()? {
        proxmox_router::http_bail!(NOT_FOUND, "incomplete checkpoint does not exist");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn discard_reports_absence_only_for_a_missing_path() -> Result<(), Error> {
    let root = tempfile::tempdir()?;
    let missing = root.path().join("missing");
    let absent = require_discard_target(&missing).unwrap_err();
    assert_eq!(
        absent
            .downcast_ref::<proxmox_router::HttpError>()
            .unwrap()
            .code,
        StatusCode::NOT_FOUND,
    );
    std::fs::create_dir(&missing)?;
    require_discard_target(&missing)?;
    let looped = root.path().join("loop");
    std::os::unix::fs::symlink("loop", &looped)?;
    let error = require_discard_target(&looped).unwrap_err();
    assert!(error.downcast_ref::<std::io::Error>().is_some());
    assert!(error.downcast_ref::<proxmox_router::HttpError>().is_none());
    Ok(())
}

fn upgrade_to_backup_protocol(
    parts: Parts,
    req_body: Incoming,
    param: Value,
    _info: &ApiMethod,
    rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    async move {
        let debug = param["debug"].as_bool().unwrap_or(false);
        let benchmark = param["benchmark"].as_bool().unwrap_or(false);
        let no_cache = param["no-cache"].as_bool().unwrap_or(false);
        // Keep the secret out of query strings/access logs. Normal sessions
        // neither request this extension nor retain unfinished snapshots.
        let resume_token = if param["pbsx-resume"].as_bool().unwrap_or(false) {
            let token = parts
                .headers
                .get("pbsx-resume-token")
                .ok_or_else(|| format_err!("missing resume token header"))?
                .to_str()?
                .to_owned();
            BackupEnvironment::validate_resume_token(&token)?;
            Some(token)
        } else {
            None
        };
        let discard_resume = param["pbsx-resume-discard"].as_bool().unwrap_or(false);
        if discard_resume && resume_token.is_none() {
            bail!("discard requires a resume token");
        }

        let auth_id: Authid = rpcenv.get_auth_id().unwrap().parse()?;

        let store = required_string_param(&param, "store")?.to_owned();
        let backup_ns = optional_ns_param(&param)?;
        let backup_dir_arg = pbs_api_types::BackupDir::deserialize(&param)?;

        let user_info = CachedUserInfo::new()?;

        // Generated keys use ordinary PBS namespace ACLs and group ownership.
        // Keep revoked-key detection, without binding the backup ID to agent identity.
        crate::server::host::host_for_upload_auth(&auth_id)?;

        user_info
            .check_privs(
                &auth_id,
                &backup_ns.acl_path(&store),
                PRIV_DATASTORE_BACKUP,
                false,
            )
            .map_err(|err| http_err!(FORBIDDEN, "{err}"))?;

        let lookup = crate::tools::lookup_with(&store, Operation::Write);
        let datastore = DataStore::lookup_datastore(lookup)?;
        if resume_token.is_some()
            && (benchmark
                || backup_dir_arg.ty() != BackupType::Host
                || !matches!(
                    datastore.backend()?,
                    pbs_datastore::DatastoreBackend::Filesystem
                ))
        {
            bail!("resumable document backups require a host group on a filesystem datastore");
        }

        let protocols = parts
            .headers
            .get("UPGRADE")
            .ok_or_else(|| format_err!("missing Upgrade header"))?
            .to_str()?;

        if protocols != PROXMOX_BACKUP_PROTOCOL_ID_V1!() {
            bail!("invalid protocol name");
        }

        if parts.version >= hyper::http::version::Version::HTTP_2 {
            bail!(
                "unexpected http version '{:?}' (expected version < 2)",
                parts.version
            );
        }

        if !datastore.namespace_path(&backup_ns).try_exists()? {
            proxmox_router::http_bail!(NOT_FOUND, "namespace not found");
        }

        // FIXME: include namespace here?
        let worker_id = format!("{}:{}/{}", store, backup_dir_arg.ty(), backup_dir_arg.id());

        let env_type = rpcenv.env_type();

        let backup_group = datastore.backup_group(backup_ns, backup_dir_arg.group.clone());

        let worker_type = if backup_group.backup_type() == BackupType::Host
            && backup_group.backup_id() == "benchmark"
        {
            if !benchmark {
                bail!("unable to run benchmark without --benchmark flags");
            }
            "benchmark"
        } else {
            if benchmark {
                bail!("benchmark flags is only allowed on 'host/benchmark'");
            }
            "backup"
        };

        // lock backup group to only allow one backup per group at a time
        let (owner, group_guard) = if discard_resume {
            let group_path = backup_group.full_group_path();
            require_discard_target(&group_path)?;
            let guard = backup_group.lock()?;
            require_discard_target(&group_path)?;
            (backup_group.get_owner()?, guard)
        } else {
            datastore.create_locked_backup_group(
                backup_group.backup_ns(),
                backup_group.as_ref(),
                &auth_id,
            )?
        };

        // permission check
        let correct_owner = crate::server::host::check_host_backup_owner(
            &owner,
            &auth_id,
            &store,
            backup_group.backup_ns(),
            backup_group.as_ref(),
        )
        .is_ok();
        if !correct_owner && worker_type != "benchmark" {
            // only the owner is allowed to create additional snapshots
            bail!("backup owner check failed ({} != {})", auth_id, owner);
        }

        let last_backup = if discard_resume {
            // Cancelling an incomplete snapshot depends only on that snapshot,
            // even if an unrelated previous manifest is unreadable.
            None
        } else {
            let info = backup_group.last_backup(true).unwrap_or(None);
            if let Some(info) = info {
                let (manifest, _) = info.backup_dir.load_manifest()?;
                match manifest.verify_state() {
                    Ok(Some(verify)) => match verify.state {
                        VerifyState::Ok => Some(info),
                        VerifyState::Failed => None,
                    },
                    Ok(None) => {
                        // no verify state found, treat as valid
                        Some(info)
                    }
                    Err(err) => {
                        warn!("error parsing the snapshot manifest: {err:#}");
                        Some(info)
                    }
                }
            } else {
                None
            }
        };

        let backup_dir = backup_group.backup_dir(backup_dir_arg.time)?;
        let resuming_existing = if discard_resume {
            require_discard_target(&backup_dir.full_path())?;
            true
        } else {
            resume_token.is_some() && backup_dir.full_path().try_exists()?
        };

        let last_guard = if let Some(last) = &last_backup {
            if !resuming_existing && backup_dir.backup_time() <= last.backup_dir.backup_time() {
                bail!("backup timestamp is older than last backup.");
            }

            // lock last snapshot to prevent forgetting/pruning it during backup
            let guard = last
                .backup_dir
                .lock_shared()
                .with_context(|| format!("while locking last snapshot during backup '{last:?}'"))?;
            Some(guard)
        } else {
            None
        };

        let (path, is_new, snap_guard) = if discard_resume {
            let guard = backup_dir.lock()?;
            require_discard_target(&backup_dir.full_path())?;
            (backup_dir.relative_path(), false, guard)
        } else {
            datastore.create_locked_backup_dir(backup_dir.backup_ns(), backup_dir.as_ref())?
        };
        if !is_new {
            if let Some(token) = &resume_token {
                // Authorize before entering a worker: failure must never delete
                // another client's paused snapshot in the error-cleanup path.
                BackupEnvironment::authorize_resume(&backup_dir.full_path(), &auth_id, token)?;
            } else {
                bail!("backup directory already exists.");
            }
        }

        WorkerTask::spawn(
            worker_type,
            Some(worker_id),
            auth_id.to_string(),
            true,
            move |worker| async move {
                // Keep flock for the backup runtime by storing guards in backup env shared state.
                // Drop them on successful backup finish or when dropping the env after cleanup in
                // case of errors. The former is required for immediate subsequent backups (e.g.
                // during a push sync) to be able to lock the group and snapshots.
                let chunk_store_guard = datastore.try_shared_chunk_store_lock()?;
                let backup_lock_guards =
                    BackupLockGuards::new(last_guard, group_guard, snap_guard, chunk_store_guard);

                let mut env = BackupEnvironment::new(
                    env_type,
                    auth_id,
                    worker.clone(),
                    datastore,
                    backup_dir,
                    no_cache,
                    backup_lock_guards,
                )?;

                env.debug = debug;
                env.last_backup = last_backup;
                if !discard_resume {
                    if let Some(token) = &resume_token {
                        env.configure_resume(token, !is_new)?;
                    }
                }

                let origin = match rpcenv.get_client_ip().map(|addr| addr.ip()) {
                    Some(ip) => format!(" from {ip}"),
                    None => "".into(),
                };
                env.log(format!(
                    "starting new {worker_type} on datastore '{store}'{origin}: {path:?}",
                ));

                let service =
                    H2Service::new(env.clone(), worker.clone(), &BACKUP_API_ROUTER, debug);

                let abort_future = worker.abort_future();

                let env2 = env.clone();

                let mut req_fut = hyper::upgrade::on(Request::from_parts(parts, req_body))
                    .map_err(Error::from)
                    .and_then(move |conn| {
                        env2.debug("protocol upgrade done");

                        let mut http =
                            hyper::server::conn::http2::Builder::new(ExecInheritLogContext);
                        // increase window size: todo - find optiomal size
                        let window_size = 32 * 1024 * 1024; // max = (1 << 31) - 2
                        http.initial_stream_window_size(window_size);
                        http.initial_connection_window_size(window_size);
                        http.max_frame_size(4 * 1024 * 1024);

                        let env3 = env2.clone();
                        http.serve_connection(conn, TowerToHyperService::new(service))
                            .map(move |result| {
                                match result {
                                    Err(err) => {
                                        // Avoid  Transport endpoint is not connected (os error 107)
                                        // fixme: find a better way to test for that error
                                        if err.to_string().starts_with("connection error")
                                            && env3.finished()
                                        {
                                            Ok(())
                                        } else {
                                            Err(Error::from(err))
                                        }
                                    }
                                    Ok(()) => Ok(()),
                                }
                            })
                    });
                let mut abort_future = abort_future.map(|_| Err(format_err!("task aborted")));

                let res = select! {
                    req = req_fut => req,
                    abrt = abort_future => abrt,
                };
                if benchmark {
                    env.log("benchmark finished successfully");
                    proxmox_async::runtime::block_in_place(|| {
                        env.datastore.remove_backup_dir(
                            env.backup_dir.backup_ns(),
                            env.backup_dir.as_ref(),
                            true,
                        )
                    })?;
                    return Ok(());
                }

                let verify = |env: BackupEnvironment| {
                    if let Err(err) = env.verify_after_complete() {
                        env.log(format!(
                            "backup finished, but starting the requested verify task failed: {err}"
                        ));
                    }
                };

                match (res, env.ensure_finished()) {
                    (Ok(_), Ok(())) => {
                        env.log("backup finished successfully");
                        verify(env);
                        Ok(())
                    }
                    (Err(err), Ok(())) => {
                        // ignore errors after finish
                        env.log(format!("backup had errors but finished: {err}"));
                        verify(env);
                        Ok(())
                    }
                    (Ok(_), Err(err)) => {
                        env.log(format!("backup ended and finish failed: {err}"));
                        if env.retain_resume_checkpoint() && worker.check_abort().is_ok() {
                            env.log("retaining unfinished checkpoint for this client's resume");
                            return Err(err);
                        }
                        env.log("removing unfinished backup");
                        proxmox_async::runtime::block_in_place(|| {
                            env.datastore.remove_backup_dir(
                                env.backup_dir.backup_ns(),
                                env.backup_dir.as_ref(),
                                true,
                            )
                        })?;
                        Err(err)
                    }
                    (Err(err), Err(_)) => {
                        env.log(format!("backup failed: {err}"));
                        if env.retain_resume_checkpoint() && worker.check_abort().is_ok() {
                            env.log("retaining unfinished checkpoint for this client's resume");
                            return Err(err);
                        }
                        env.log("removing failed backup");
                        proxmox_async::runtime::block_in_place(|| {
                            env.datastore.remove_backup_dir(
                                env.backup_dir.backup_ns(),
                                env.backup_dir.as_ref(),
                                true,
                            )
                        })?;
                        Err(err)
                    }
                }
            },
        )?;

        let response = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(CONNECTION, HeaderValue::from_static("upgrade"))
            .header(
                UPGRADE,
                HeaderValue::from_static(PROXMOX_BACKUP_PROTOCOL_ID_V1!()),
            )
            .body(Body::empty())?;

        Ok(response)
    }
    .boxed()
}

const BACKUP_API_SUBDIRS: SubdirMap = &[
    ("blob", &Router::new().upload(&API_METHOD_UPLOAD_BLOB)),
    (
        "dynamic_chunk",
        &Router::new().upload(&API_METHOD_UPLOAD_DYNAMIC_CHUNK),
    ),
    (
        "dynamic_close",
        &Router::new().post(&API_METHOD_CLOSE_DYNAMIC_INDEX),
    ),
    (
        "dynamic_index",
        &Router::new()
            .post(&API_METHOD_CREATE_DYNAMIC_INDEX)
            .put(&API_METHOD_DYNAMIC_APPEND),
    ),
    (
        "finish",
        &Router::new().post(&ApiMethod::new(
            &ApiHandler::Sync(&finish_backup),
            &ObjectSchema::new("Mark backup as finished.", &[]),
        )),
    ),
    (
        "fixed_chunk",
        &Router::new().upload(&API_METHOD_UPLOAD_FIXED_CHUNK),
    ),
    (
        "fixed_close",
        &Router::new().post(&API_METHOD_CLOSE_FIXED_INDEX),
    ),
    (
        "fixed_index",
        &Router::new()
            .post(&API_METHOD_CREATE_FIXED_INDEX)
            .put(&API_METHOD_FIXED_APPEND),
    ),
    (
        "previous",
        &Router::new().download(&API_METHOD_DOWNLOAD_PREVIOUS),
    ),
    (
        "previous_backup_time",
        &Router::new().get(&API_METHOD_GET_PREVIOUS_BACKUP_TIME),
    ),
    (
        "resume",
        &Router::new()
            .get(&API_METHOD_RESUME_STATUS)
            .post(&API_METHOD_RESUME_CHECKPOINT),
    ),
    (
        "resume_download",
        &Router::new().download(&API_METHOD_RESUME_DOWNLOAD),
    ),
    (
        "resume_state",
        &Router::new().upload(&API_METHOD_RESUME_STATE),
    ),
    (
        "speedtest",
        &Router::new().upload(&API_METHOD_UPLOAD_SPEEDTEST),
    ),
];

pub const BACKUP_API_ROUTER: Router = Router::new()
    .get(&list_subdirs_api_method!(BACKUP_API_SUBDIRS))
    .subdirs(BACKUP_API_SUBDIRS);

const API_METHOD_RESUME_STATUS: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&resume_status),
    &ObjectSchema::new("Get this session's PBS-X checkpoint.", &[]),
);
fn resume_status(
    _param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();
    env.resume_status()
}

const API_METHOD_RESUME_CHECKPOINT: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&resume_checkpoint),
    &ObjectSchema::new(
        "Commit acknowledged document stream prefixes.",
        &[
            (
                "sequence",
                false,
                &IntegerSchema::new("Next checkpoint sequence.")
                    .minimum(1)
                    .schema(),
            ),
            (
                "streams",
                false,
                &StringSchema::new("JSON expected stream prefixes.")
                    .max_length(4096)
                    .schema(),
            ),
        ],
    ),
);
fn resume_checkpoint(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();
    let sequence = param["sequence"]
        .as_u64()
        .ok_or_else(|| format_err!("invalid checkpoint sequence"))?;
    let expected: Value = serde_json::from_str(required_string_param(&param, "streams")?)?;
    proxmox_async::runtime::block_in_place(|| env.checkpoint_resume(sequence, &expected))
}

const API_METHOD_RESUME_DOWNLOAD: ApiMethod = ApiMethod::new(
    &ApiHandler::AsyncHttp(&resume_download),
    &ObjectSchema::new(
        "Download this authenticated session's checkpoint state or index.",
        &[(
            "name",
            false,
            &StringSchema::new("state or root archive index name.")
                .max_length(64)
                .schema(),
        )],
    ),
);
fn resume_download(
    _parts: Parts,
    _body: Incoming,
    param: Value,
    _info: &ApiMethod,
    rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    async move {
        let env: &BackupEnvironment = rpcenv.as_ref();
        let name = required_string_param(&param, "name")?;
        let path = proxmox_async::runtime::block_in_place(|| env.resume_download_path(name))?;
        crate::api2::helpers::create_download_response(path).await
    }
    .boxed()
}

const API_METHOD_RESUME_STATE: ApiMethod = ApiMethod::new(
    &ApiHandler::AsyncHttp(&resume_state),
    &ObjectSchema::new(
        "Upload opaque encrypted continuation state.",
        &[
            (
                "encoded-size",
                false,
                &IntegerSchema::new("Encrypted continuation bytes.")
                    .minimum(32)
                    .maximum(16 << 20)
                    .schema(),
            ),
            (
                "sequence",
                false,
                &IntegerSchema::new("Next checkpoint sequence.")
                    .minimum(1)
                    .schema(),
            ),
        ],
    ),
);
fn resume_state(
    _parts: Parts,
    body: Incoming,
    param: Value,
    _info: &ApiMethod,
    rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    async move {
        use http_body_util::BodyDataStream;
        let env: &BackupEnvironment = rpcenv.as_ref();
        let size = required_integer_param(&param, "encoded-size")? as usize;
        let sequence = param["sequence"]
            .as_u64()
            .ok_or_else(|| format_err!("invalid continuation sequence"))?;
        let mut stream = BodyDataStream::new(body);
        let mut data = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if data.len() + chunk.len() > size {
                bail!("continuation upload exceeds announced size");
            }
            data.extend_from_slice(&chunk);
        }
        if data.len() != size {
            bail!("continuation upload is incomplete");
        }
        let result =
            proxmox_async::runtime::block_in_place(|| env.upload_resume_state(sequence, &data));
        Ok(env.format_response(result))
    }
    .boxed()
}

#[sortable]
pub const API_METHOD_CREATE_DYNAMIC_INDEX: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&create_dynamic_index),
    &ObjectSchema::new(
        "Create dynamic chunk index file.",
        &sorted!([("archive-name", false, &BACKUP_ARCHIVE_NAME_SCHEMA),]),
    ),
);

fn create_dynamic_index(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();

    let name = required_string_param(&param, "archive-name")?;
    let archive_name = BackupArchiveName::try_from_strict(name)?;

    if archive_name.archive_type() != ArchiveType::DynamicIndex {
        bail!("wrong archive extension: '{}'", archive_name.as_ref());
    }

    let mut path = env.backup_dir.relative_path();
    path.push(archive_name.as_ref());

    let index = env.datastore.create_dynamic_writer(&path)?;
    let wid = env.register_dynamic_writer(index, archive_name)?;

    env.log(format!("created new dynamic index {wid} ({path:?})"));

    Ok(json!(wid))
}

#[sortable]
pub const API_METHOD_CREATE_FIXED_INDEX: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&create_fixed_index),
    &ObjectSchema::new(
        "Create fixed chunk index file.",
        &sorted!([
            ("archive-name", false, &BACKUP_ARCHIVE_NAME_SCHEMA),
            (
                "size",
                true,
                &IntegerSchema::new("File size.").minimum(1).schema()
            ),
            (
                "reuse-csum",
                true,
                &StringSchema::new(
                    "If set, compare last backup's \
                csum and reuse index for incremental backup if it matches."
                )
                .schema()
            ),
        ]),
    ),
);

fn create_fixed_index(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();

    let name = required_string_param(&param, "archive-name")?;
    let archive_name = BackupArchiveName::try_from_strict(name)?;
    let size = param["size"].as_u64();
    let reuse_csum = param["reuse-csum"].as_str();

    if archive_name.archive_type() != ArchiveType::FixedIndex {
        bail!("wrong archive extension: '{}'", archive_name.as_ref());
    }

    let mut path = env.backup_dir.relative_path();
    path.push(archive_name.as_ref());

    let chunk_size = FIXED_CHUNK_SIZE;

    // do incremental backup if csum is set
    let mut reader = None;
    let mut incremental = false;
    if let Some(csum) = reuse_csum {
        incremental = true;

        if size.is_none() {
            bail!("size is required for incremental backups");
        }

        let last_backup = match &env.last_backup {
            Some(info) => info,
            None => {
                bail!("cannot reuse index - no valid previous backup exists");
            }
        };

        let mut last_path = last_backup.backup_dir.relative_path();
        last_path.push(archive_name.as_ref());

        let index = match env.datastore.open_fixed_reader(last_path) {
            Ok(index) => index,
            Err(_) => {
                bail!("cannot reuse index - no previous backup exists for archive");
            }
        };

        let (old_csum, _) = index.compute_csum();
        let old_csum = hex::encode(old_csum);
        if old_csum != csum {
            bail!(
                "expected csum ({}) doesn't match last backup's ({}), cannot do incremental backup",
                csum,
                old_csum
            );
        }

        reader = Some(index);
    }

    let mut writer = env.datastore.create_fixed_writer(&path, size, chunk_size)?;

    if let Some(reader) = reader {
        // compares chunk count instead of size for backwards compatibility
        if writer.index_length() != reader.index_count() {
            bail!(
                "cannot reuse index - index sizes not equal ({} != {})",
                writer.index_length(),
                reader.index_count()
            );
        }
        writer.clone_data_from(&reader)?;
    }

    let wid = env.register_fixed_writer(writer, archive_name, size, chunk_size, incremental)?;

    env.log(format!("created new fixed index {wid} ({path:?})"));

    Ok(json!(wid))
}

#[sortable]
pub const API_METHOD_DYNAMIC_APPEND: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&dynamic_append),
    &ObjectSchema::new(
        "Append chunk to dynamic index writer.",
        &sorted!([
            (
                "wid",
                false,
                &IntegerSchema::new("Dynamic writer ID.")
                    .minimum(1)
                    .maximum(256)
                    .schema()
            ),
            (
                "digest-list",
                false,
                &ArraySchema::new("Chunk digest list.", &CHUNK_DIGEST_SCHEMA).schema()
            ),
            (
                "offset-list",
                false,
                &ArraySchema::new(
                    "Chunk offset list.",
                    &IntegerSchema::new("Corresponding chunk offsets.")
                        .minimum(0)
                        .schema()
                )
                .schema()
            ),
        ]),
    ),
);

fn dynamic_append(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let wid = required_integer_param(&param, "wid")? as usize;
    let digest_list = required_array_param(&param, "digest-list")?;
    let offset_list = required_array_param(&param, "offset-list")?;

    if offset_list.len() != digest_list.len() {
        bail!(
            "offset list has wrong length ({} != {})",
            offset_list.len(),
            digest_list.len()
        );
    }

    let env: &BackupEnvironment = rpcenv.as_ref();

    env.debug(format!("dynamic_append {} chunks", digest_list.len()));

    for (i, item) in digest_list.iter().enumerate() {
        let digest_str = item.as_str().unwrap();
        let digest = <[u8; 32]>::from_hex(digest_str)?;
        let offset = offset_list[i].as_u64().unwrap();
        let size = env
            .lookup_chunk(&digest)
            .ok_or_else(|| format_err!("no such chunk {}", digest_str))?;

        env.dynamic_writer_append_chunk(wid, offset, size, &digest)?;

        env.debug(format!(
            "successfully added chunk {digest_str} to dynamic index {wid} (offset {offset}, size {size})"
        ));
    }

    Ok(Value::Null)
}

#[sortable]
pub const API_METHOD_FIXED_APPEND: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&fixed_append),
    &ObjectSchema::new(
        "Append chunk to fixed index writer.",
        &sorted!([
            (
                "wid",
                false,
                &IntegerSchema::new("Fixed writer ID.")
                    .minimum(1)
                    .maximum(256)
                    .schema()
            ),
            (
                "digest-list",
                false,
                &ArraySchema::new("Chunk digest list.", &CHUNK_DIGEST_SCHEMA).schema()
            ),
            (
                "offset-list",
                false,
                &ArraySchema::new(
                    "Chunk offset list.",
                    &IntegerSchema::new("Corresponding chunk offsets.")
                        .minimum(0)
                        .schema()
                )
                .schema()
            )
        ]),
    ),
);

fn fixed_append(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let wid = required_integer_param(&param, "wid")? as usize;
    let digest_list = required_array_param(&param, "digest-list")?;
    let offset_list = required_array_param(&param, "offset-list")?;

    if offset_list.len() != digest_list.len() {
        bail!(
            "offset list has wrong length ({} != {})",
            offset_list.len(),
            digest_list.len()
        );
    }

    let env: &BackupEnvironment = rpcenv.as_ref();

    env.debug(format!("fixed_append {} chunks", digest_list.len()));

    for (i, item) in digest_list.iter().enumerate() {
        let digest_str = item.as_str().unwrap();
        let digest = <[u8; 32]>::from_hex(digest_str)?;
        let offset = offset_list[i].as_u64().unwrap();
        let size = env
            .lookup_chunk(&digest)
            .ok_or_else(|| format_err!("no such chunk {}", digest_str))?;

        env.fixed_writer_append_chunk(wid, offset, size, &digest)?;

        env.debug(format!(
            "successfully added chunk {digest_str} to fixed index {wid} (offset {offset}, size {size})"
        ));
    }

    Ok(Value::Null)
}

#[sortable]
pub const API_METHOD_CLOSE_DYNAMIC_INDEX: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&close_dynamic_index),
    &ObjectSchema::new(
        "Close dynamic index writer.",
        &sorted!([
            (
                "wid",
                false,
                &IntegerSchema::new("Dynamic writer ID.")
                    .minimum(1)
                    .maximum(256)
                    .schema()
            ),
            (
                "chunk-count",
                false,
                &IntegerSchema::new(
                    "Chunk count. This is used to verify that the server got all chunks."
                )
                .minimum(1)
                .schema()
            ),
            (
                "size",
                false,
                &IntegerSchema::new(
                    "File size. This is used to verify that the server got all data."
                )
                .minimum(1)
                .schema()
            ),
            (
                "csum",
                false,
                &StringSchema::new("Digest list checksum.").schema()
            ),
        ]),
    ),
);

fn close_dynamic_index(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let wid = required_integer_param(&param, "wid")? as usize;
    let chunk_count = required_integer_param(&param, "chunk-count")? as u64;
    let size = required_integer_param(&param, "size")? as u64;
    let csum_str = required_string_param(&param, "csum")?;
    let csum = <[u8; 32]>::from_hex(csum_str)?;

    let env: &BackupEnvironment = rpcenv.as_ref();

    env.dynamic_writer_close(wid, chunk_count, size, csum)?;

    env.log(format!("successfully closed dynamic index {wid}"));

    Ok(Value::Null)
}

#[sortable]
pub const API_METHOD_CLOSE_FIXED_INDEX: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&close_fixed_index),
    &ObjectSchema::new(
        "Close fixed index writer.",
        &sorted!([
            (
                "wid",
                false,
                &IntegerSchema::new("Fixed writer ID.")
                    .minimum(1)
                    .maximum(256)
                    .schema()
            ),
            (
                "chunk-count",
                false,
                &IntegerSchema::new("Number of new and re-indexed chunks. Used to verify that the server got all chunk digests.")
                    .minimum(0)
                    .schema()
            ),
            (
                "size",
                false,
                &IntegerSchema::new("File size. This is used to verify that the server got all data. Ignored for incremental backups.")
                    .minimum(0)
                    .schema()
            ),
            ("csum", false, &StringSchema::new("Digest list checksum.").schema()),
        ]),
    )
);

fn close_fixed_index(
    param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let wid = required_integer_param(&param, "wid")? as usize;
    let chunk_count = required_integer_param(&param, "chunk-count")? as u64;
    let size = required_integer_param(&param, "size")? as u64;
    let csum_str = required_string_param(&param, "csum")?;
    let csum = <[u8; 32]>::from_hex(csum_str)?;

    let env: &BackupEnvironment = rpcenv.as_ref();

    env.fixed_writer_close(wid, chunk_count, size, csum)?;

    env.log(format!("successfully closed fixed index {wid}"));

    Ok(Value::Null)
}

fn finish_backup(
    _param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();

    env.finish_backup()?;
    env.log("successfully finished backup");

    Ok(Value::Null)
}

#[sortable]
pub const API_METHOD_GET_PREVIOUS_BACKUP_TIME: ApiMethod = ApiMethod::new(
    &ApiHandler::Sync(&get_previous_backup_time),
    &ObjectSchema::new("Get previous backup time.", &[]),
);

fn get_previous_backup_time(
    _param: Value,
    _info: &ApiMethod,
    rpcenv: &mut dyn RpcEnvironment,
) -> Result<Value, Error> {
    let env: &BackupEnvironment = rpcenv.as_ref();

    let backup_time = env
        .last_backup
        .as_ref()
        .map(|info| info.backup_dir.backup_time());

    Ok(json!(backup_time))
}

#[sortable]
pub const API_METHOD_DOWNLOAD_PREVIOUS: ApiMethod = ApiMethod::new(
    &ApiHandler::AsyncHttp(&download_previous),
    &ObjectSchema::new(
        "Download archive from previous backup.",
        &sorted!([("archive-name", false, &BACKUP_ARCHIVE_NAME_SCHEMA)]),
    ),
);

fn download_previous(
    _parts: Parts,
    _req_body: Incoming,
    param: Value,
    _info: &ApiMethod,
    rpcenv: Box<dyn RpcEnvironment>,
) -> ApiResponseFuture {
    async move {
        let env: &BackupEnvironment = rpcenv.as_ref();

        let archive_name = required_string_param(&param, "archive-name")?.to_owned();

        let last_backup = match &env.last_backup {
            Some(info) => info,
            None => bail!("no valid previous backup"),
        };

        let mut path = last_backup.backup_dir.full_path();
        path.push(&archive_name);

        {
            let index: Option<Box<dyn IndexFile>> = match ArchiveType::from_path(&archive_name)? {
                ArchiveType::FixedIndex => {
                    let index = env.datastore.open_fixed_reader(&path)?;
                    Some(Box::new(index))
                }
                ArchiveType::DynamicIndex => {
                    let index = env.datastore.open_dynamic_reader(&path)?;
                    Some(Box::new(index))
                }
                _ => None,
            };
            if let Some(index) = index {
                env.log(format!(
                    "register chunks in '{archive_name}' from previous backup '{}'.",
                    last_backup.backup_dir.dir(),
                ));

                for pos in 0..index.index_count() {
                    let info = index.chunk_info(pos).unwrap();
                    let size = info.range.end - info.range.start;
                    env.register_chunk(info.digest, size as u32)?;
                }
            }
        }

        env.log(format!(
            "download '{archive_name}' from previous backup '{}'.",
            last_backup.backup_dir.dir(),
        ));
        crate::api2::helpers::create_download_response(path).await
    }
    .boxed()
}
