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

/// Gives the superuser `id`, made by the transaction `tx`, its role in that transaction, so
/// that the account is never there without it (without a role it is an owner).
pub(crate) async fn set_role_in(
    core: &Core,
    tx: &impl GenericClient,
    effects: &mut crate::ledger::Ledger,
    id: &str,
    role: crate::roles::Role,
) -> Result<(), ApiError> {
    crate::roles::lock_owners_in(tx).await?;
    lock(tx).await.map_err(|e| ApiError::internal(e.into()))?;
    let current = Settings::load(tx, core.secrets_key())
        .await
        .map_err(ApiError::internal)?;
    let before = Before::of(&current);
    let mut next = current.clone();
    next.superuser_roles
        .insert(id.to_string(), role.as_str().to_string());
    next.revision = next
        .save(tx, core.secrets_key(), Some(&current))
        .await
        .map_err(ApiError::internal)?;
    crate::cluster::send(tx, &crate::cluster::Message::Settings)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    effects.saved_settings(next, before);
    Ok(())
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
    let mut client = core.db().get().await?;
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
    let before = Before::of(&current);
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
    crate::cluster::send(&tx, &crate::cluster::Message::Settings)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    let committed = tx.commit().await.map_err(|e| ApiError::internal(e.into()));
    drop(client);
    let mut ledger = crate::ledger::Ledger::default();
    ledger.saved_settings(next.clone(), before);
    ledger.apply(core, committed).await?;
    Ok(next)
}

/// What a change of the settings started from, as the transaction that made it read them
/// (not the cache, which a reload may have updated meanwhile): what follows the change on the
/// instance that committed it depends on it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Before {
    /// How many automatic backups were kept.
    kept: u32,
    /// What the dispatcher of record changes went by (see [`crate::events::state`]).
    watching: (String, bool),
}

impl Before {
    pub(crate) fn of(settings: &Settings) -> Self {
        Self {
            kept: settings.backups.cron_max_keep,
            watching: crate::events::state(settings),
        }
    }
}

/// Publishes settings that this instance has just committed, changed from `before`, and runs
/// what follows a committed change: what follows any change on every instance (from
/// [`Core::publish`], here or when this instance hears its own notice, whichever comes first),
/// and, here only, what is done once for the whole cluster or wakes this instance sooner.
pub(crate) fn committed(core: &Arc<Core>, settings: Settings, before: &Before) {
    let prune = before.kept != settings.backups.cron_max_keep;
    let watching_changed = before.watching != crate::events::state(&settings);
    // (published only if the cache doesn't already hold a newer revision: a reload that got
    // there first has read this change or a later one; when the cache holds a newer one than
    // a change just committed has, the settings are read again, which also notices a database
    // that went back to an earlier state)
    if !core
        .publish(settings, crate::core::Accept::NotOlder)
        .taken()
    {
        crate::realtime::keep_reloading_settings(core);
    }
    if watching_changed {
        core.realtime.dispatch.notify_one();
    }
    // a lower number of automatic backups to keep applies at once, not at the next backup (and
    // only then: listing the backups, maybe in S3, isn't for every change of the settings)
    if prune {
        let core = core.clone();
        tokio::spawn(async move {
            if let Err(err) = crate::backups::prune_automatic(&core).await {
                tracing::warn!(error = %err, "failed to delete the automatic backups beyond the new limit");
            }
        });
    }
}

/// [`apply_patch`] in a transaction that someone else commits (a hook's): the settings are read
/// under the lock, as stored, only the sections that changed are written, and who watches for
/// record changes follows. Topic rules are checked against `registry`, the collections as the
/// transaction has them. The caller publishes the result once the transaction commits (see
/// [`committed`]), with what it was changed from.
pub(crate) async fn patch_in(
    core: &Core,
    tx: &deadpool_postgres::Transaction<'_>,
    registry: &crate::collections::store::Registry,
    body: Map<String, Value>,
    replay: bool,
) -> Result<(Settings, Before), ApiError> {
    lock(tx).await.map_err(|e| ApiError::internal(e.into()))?;
    let current = Settings::load(tx, core.secrets_key())
        .await
        .map_err(ApiError::internal)?;
    let before = Before::of(&current);
    let mut next = prepare_patch(&current, body, registry, replay)?;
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
    crate::cluster::send(tx, &crate::cluster::Message::Settings)
        .await
        .map_err(|e| ApiError::internal(e.into()))?;
    Ok((next, before))
}

/// Merges `body` (sections of settings) into the current settings, validates and saves them
/// and tells the other instances.
pub(crate) async fn apply_patch(
    core: &Arc<Core>,
    body: Map<String, Value>,
) -> Result<Settings, ApiError> {
    let mut before = None;
    let settings = modify(core, |current| {
        before = Some(current.revision);
        prepare_patch(current, body, &core.registry(), false)
    })
    .await?;
    // a save that changed nothing runs the hooks too, as in PocketBase; one that changed
    // something ran them when it was published
    if before == Some(settings.revision) {
        reloaded(core);
    }
    Ok(settings)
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

/// `current` with the sections of `body` merged in, validated (topic rules against
/// `registry`).
pub(crate) fn prepare_patch(
    current: &Settings,
    body: Map<String, Value>,
    registry: &crate::collections::store::Registry,
    replay: bool,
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
    let mut errors = validate(&settings);
    // (only when they change: a collection deleted since a rule named it doesn't stop the
    // other sections from being saved)
    if settings.realtime != current.realtime {
        validate_realtime(&settings.realtime, registry, &mut errors);
        if replay {
            crate::collections::validate::keep_back_relations(&mut errors, "settings");
        }
    }
    // (only when it changes: a larger value saved by an earlier version, which the cleanup
    // limits, doesn't stop other settings from being saved)
    if settings.logs.max_days != current.logs.max_days
        && settings.logs.max_days > crate::logs::MAX_DAYS
    {
        errors.invalid(
            "logs.maxDays",
            format!("Must be at most {}.", crate::logs::MAX_DAYS),
        );
    }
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
