//! Reading and writing the stored settings: the settings lock, patches, reloads and upgrades
//! of the stored format.

use super::*;

/// Keeps the stored secrets that an update left empty (`merged`: the settings' JSON with the
/// update applied).
pub(super) fn keep_secrets(merged: &mut Value, current: &Value) {
    for section in SECTIONS {
        for pointer in section.secrets {
            let Some(new) = secret_at(&mut merged[section.name], pointer) else {
                continue;
            };
            if !new.is_empty() {
                continue;
            }
            if let Some(Value::String(old)) = current[section.name].pointer(pointer) {
                new.clone_from(old);
            }
        }
    }
}

/// Serializes changes of the settings until the transaction ends.
pub(super) async fn lock(tx: &impl GenericClient) -> Result<(), tokio_postgres::Error> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&SETTINGS_LOCK_KEY])
        .await
        .map(|_| ())
}

/// Converts settings stored as one value (up to 2.6) to a row per section, once. Reading
/// doesn't need it ([`Settings::load`] reads both) and any save does the same; this only makes
/// the stored form the same everywhere from the first start on.
pub(crate) async fn convert_stored(
    pool: &deadpool_postgres::Pool,
    key: Option<&crate::secrets::SecretsKey>,
) -> anyhow::Result<()> {
    let mut client = pool.get().await.map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    lock(&tx).await?;
    let legacy = tx
        .query_opt(
            "SELECT 1 FROM _slonbase.params WHERE key = $1",
            &[&LEGACY_KEY],
        )
        .await?;
    if legacy.is_none() {
        return Ok(());
    }
    Settings::load(&tx, key).await?.save(&tx, key, None).await?;
    tx.commit().await?;
    Ok(())
}
/// Changes the stored settings without the checks of the API (for tests: a definition saved
/// under earlier, looser rules).
#[doc(hidden)]
pub async fn change_unchecked(
    core: &Arc<Core>,
    change: impl FnOnce(&mut Settings),
) -> Result<(), ApiError> {
    modify(core, |current| {
        let mut settings = current.clone();
        change(&mut settings);
        Ok(settings)
    })
    .await
    .map(|_| ())
}

/// Changes the settings as they are *stored* and saves the result.
///
/// The stored settings are read under a lock, so edits made at the same time (by other requests or
/// other instances) are applied one after the other, each on top of the previous one, instead of
/// overwriting each other with a copy read earlier. `change` gets the current settings and
/// returns the new ones; the result is checked, saved, announced to the other instances (at
/// commit) and becomes this instance's settings.
pub(crate) async fn modify<F>(core: &Arc<Core>, change: F) -> Result<Settings, ApiError>
where
    F: FnOnce(&Settings) -> Result<Settings, ApiError>,
{
    modify_inner(core, false, |current, _| change(current)).await
}

/// [`modify`] for a change that could leave no owner: it takes the owners lock on the
/// transaction that writes (see [`crate::roles::lock_owners_in`]), and `change` also gets the
/// ids of the superusers as they are in that transaction.
pub(crate) async fn modify_owners<F>(core: &Arc<Core>, change: F) -> Result<Settings, ApiError>
where
    F: FnOnce(&Settings, &[String]) -> Result<Settings, ApiError>,
{
    modify_inner(core, true, change).await
}

pub(super) async fn modify_inner<F>(
    core: &Arc<Core>,
    owners: bool,
    change: F,
) -> Result<Settings, ApiError>
where
    F: FnOnce(&Settings, &[String]) -> Result<Settings, ApiError>,
{
    // (before a connection is taken, and until the new settings are published)
    let _publishing_in_order = core.settings_changes.lock().await;
    let mut client = core
        .db()
        .get()
        .await
        .map_err(|e| ApiError::internal(crate::db::describe_pool_error(e)))?;
    let tx = client
        .transaction()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // (the owners lock before the settings lock, always: the delete of a superuser takes the
    // first only)
    let ids: Vec<String> = if owners {
        crate::roles::lock_owners_in(&tx).await?;
        tx.query("SELECT id FROM slonbase._superusers", &[])
            .await
            .map_err(|e| ApiError::internal(e.into()))?
            .iter()
            .map(|r| r.get(0))
            .collect()
    } else {
        Vec::new()
    };
    lock(&tx).await.map_err(|e| ApiError::internal(e.into()))?;
    let current = Settings::load(&tx, core.secrets_key())
        .await
        .map_err(ApiError::internal)?;
    let mut next = change(&current, &ids)?;
    crate::assets::check_uses(&tx, &next).await?;
    // (the revision these settings have once committed)
    next.revision = next
        .save(&tx, core.secrets_key(), Some(&current))
        .await
        .map_err(ApiError::internal)?;
    // who watches for record changes, and whether automations are paused, are written with
    // the settings that say so: saved together, or not at all
    let watching_changed = crate::events::state(&current) != crate::events::state(&next);
    if watching_changed {
        crate::events::reconcile(&tx, &next)
            .await
            .map_err(ApiError::internal)?;
    }
    crate::realtime::notify(&tx, "settings")
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    drop(client);
    // (published only if the cache doesn't already hold a newer revision: a reload that got
    // there first has read this change or a later one; when the cache holds a newer one than
    // a change just committed has, the settings are read again, which also notices a database
    // that went back to an earlier state)
    if !core.publish_and_reload(next.clone()) {
        crate::realtime::keep_reloading_settings(core);
    }
    if watching_changed {
        core.realtime.dispatch.notify_one();
    }
    Ok(next)
}

/// [`apply_patch`] in a transaction that someone else commits (a hook's): the settings are read
/// under the lock, as stored, only the sections that changed are written, and who watches for
/// record changes follows. The caller publishes the result once the transaction commits.
pub(crate) async fn patch_in(
    core: &Core,
    tx: &deadpool_postgres::Transaction<'_>,
    body: Map<String, Value>,
) -> Result<(Settings, u32), ApiError> {
    lock(tx).await.map_err(|e| ApiError::internal(e.into()))?;
    let current = Settings::load(tx, core.secrets_key())
        .await
        .map_err(ApiError::internal)?;
    let mut next = prepare_patch(&current, body)?;
    crate::assets::check_uses(tx, &next).await?;
    next.revision = next
        .save(tx, core.secrets_key(), Some(&current))
        .await
        .map_err(ApiError::internal)?;
    if crate::events::state(&current) != crate::events::state(&next) {
        crate::events::reconcile(tx, &next)
            .await
            .map_err(ApiError::internal)?;
    }
    crate::realtime::notify(tx, "settings")
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    // (and how many automatic backups were kept before: a lower number prunes at commit)
    Ok((next, current.backups.cron_max_keep))
}

/// Merges `body` (sections of settings) into the current settings, validates and saves them
/// and tells the other instances.
pub(crate) async fn apply_patch(
    core: &Arc<Core>,
    body: Map<String, Value>,
) -> Result<Settings, ApiError> {
    check_topic_rules(&core.registry(), &body)?;
    let mut before = None;
    let settings = modify(core, |current| {
        before = Some((current.revision, current.backups.cron_max_keep));
        prepare_patch(current, body)
    })
    .await?;
    // a save that changed nothing runs the hooks too, as in PocketBase; one that changed
    // something ran them when it was published
    if before.is_some_and(|(revision, _)| revision == settings.revision) {
        reloaded(core);
    }
    // changing how many automatic backups to keep applies at once, not at the next backup (and
    // only then: listing the backups, maybe in S3, isn't for every change of the settings)
    if before.is_some_and(|(_, kept)| kept != settings.backups.cron_max_keep) {
        let core = core.clone();
        tokio::spawn(async move {
            if let Err(err) = crate::backups::prune_automatic(&core).await {
                tracing::warn!(error = %err, "failed to delete the automatic backups beyond the new limit");
            }
        });
    }
    Ok(settings)
}

/// Refuses a patch with a topic rule that doesn't read: it would let nobody in.
fn check_topic_rules(
    registry: &crate::collections::store::Registry,
    patch: &Map<String, Value>,
) -> Result<(), ApiError> {
    let topics = patch
        .get("realtime")
        .and_then(|r| r.get("topics"))
        .and_then(Value::as_array);
    let mut errors = Errors::new();
    for (i, topic) in topics.into_iter().flatten().enumerate() {
        let rule = topic
            .get("rule")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(wrong) = crate::topics::check_rule(rule, registry) {
            errors.invalid(
                format!("realtime.topics.{i}.rule"),
                format!("Invalid rule: {wrong}."),
            );
        }
    }
    match errors.is_empty() {
        true => Ok(()),
        false => Err(ApiError::invalid_data(
            "An error occurred while saving the new settings.",
            &errors,
        )),
    }
}

/// Runs the `on_settings_reload` handlers (in the background) after the settings changed.
pub(crate) fn reloaded(core: &Arc<Core>) {
    if !core.hooks.on_settings_reload.has_handlers(None) {
        return;
    }
    let core = core.clone();
    tokio::spawn(async move {
        let e = DataEvent::new(
            &core,
            hooks::data([("settings", core.settings().public_json())]),
        );
        if let Err(err) = core
            .hooks
            .on_settings_reload
            .trigger(None, e, |e| async { Ok(e) })
            .await
        {
            tracing::error!(error = %err.details.as_deref().unwrap_or(&err.message), "an onSettingsReload handler failed");
        }
    });
}

/// `current` with the sections of `body` merged in, validated.
pub(crate) fn prepare_patch(
    current: &Settings,
    body: Map<String, Value>,
) -> Result<Settings, ApiError> {
    let mut merged = serde_json::to_value(current).expect("settings serialize");
    for (section, value) in body {
        if SECTIONS.iter().any(|s| s.private && s.name == section) {
            continue;
        }
        let Some(target) = merged.get_mut(&section) else {
            continue; // unknown sections are ignored
        };
        if target.is_object() && !value.is_object() {
            return Err(ApiError::bad_request(format!(
                "{section:?} must be an object."
            )));
        }
        merge(target, value);
    }
    keep_secrets(
        &mut merged,
        &serde_json::to_value(current).expect("settings serialize"),
    );
    let settings: Settings = serde_json::from_value(merged)
        .map_err(|e| ApiError::bad_request(format!("Invalid settings: {e}.")))?;
    let errors = validate(&settings);
    if !errors.is_empty() {
        return Err(ApiError::invalid_data(
            "An error occurred while validating the submitted data.",
            &errors,
        ));
    }
    Ok(settings)
}

pub(super) fn invalid_field(key: &str, message: &str) -> ApiError {
    let mut errors = Errors::new();
    errors.invalid(key, message);
    ApiError::invalid_data(
        "An error occurred while validating the submitted data.",
        &errors,
    )
}
/// Turns the sign-in lockout on for an installation that has it off, once: migration 19 leaves
/// a marker, and this applies it and removes the marker (in one transaction, so a failure
/// leaves the marker for the next start). The settings may be encrypted, which is why it isn't
/// done in SQL.
pub(crate) async fn upgrade_login_lockout(
    pool: &deadpool_postgres::Pool,
    key: Option<&crate::secrets::SecretsKey>,
) -> anyhow::Result<()> {
    let mut client = pool.get().await.map_err(crate::db::describe_pool_error)?;
    let tx = client.transaction().await?;
    let marker = tx
        .query_opt(
            "SELECT 1 FROM _slonbase.params WHERE key = 'upgrade_login_lockout' FOR UPDATE",
            &[],
        )
        .await?;
    if marker.is_none() {
        return Ok(());
    }
    let stored = tx
        .query_opt(
            "SELECT 1 FROM _slonbase.params WHERE key = $1 OR starts_with(key, $2) LIMIT 1",
            &[&LEGACY_KEY, &SECTION_PREFIX],
        )
        .await?
        .is_some();
    if stored {
        let mut settings = Settings::load(&tx, key).await?;
        if settings.security.login_lockout.attempts == 0 {
            settings.security.login_lockout.attempts = DEFAULT_LOCKOUT_ATTEMPTS;
            if !(1..=60).contains(&settings.security.login_lockout.minutes) {
                settings.security.login_lockout.minutes = 15;
            }
            settings.save(&tx, key, None).await?;
            tracing::info!(
                "the sign-in lockout is now on ({DEFAULT_LOCKOUT_ATTEMPTS} failed sign-ins per identity and address in {} minutes); turn it off in Settings, Security",
                settings.security.login_lockout.minutes
            );
        }
    }
    tx.execute(
        "DELETE FROM _slonbase.params WHERE key = 'upgrade_login_lockout'",
        &[],
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
