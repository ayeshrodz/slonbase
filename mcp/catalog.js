// Slonbase src/server.rs at bcef5c3. Each row defines one named operation.
// Access, method, operation name, route, payload codec, optional usage hint.
const definitions = `
read GET health health none Check data.setupRequired before using the installation.
read GET list_collections collections list
read GET get_collection collections/{collection}
admin POST create_collection collections json Supply name, type, fields, indexes and API rules. Null rules restrict access to superusers.
admin PATCH update_collection collections/{collection} json Changing fields or rules can destroy data or expose records.
admin DELETE delete_collection collections/{collection}
admin PUT import_collections collections/import schema
read GET collection_counts collections/meta/counts
read GET list_scaffolds collections/meta/scaffolds
read GET list_oauth_providers collections/meta/oauth2-providers
read GET time_series collections/meta/time-series
admin POST preview_view collections/meta/dry-run-view json Supply query (a SELECT statement).
admin POST refresh_view collections/{collection}/refresh
admin DELETE truncate_collection collections/{collection}/truncate
read GET list_records collections/{collection}/records list
read GET get_record collections/{collection}/records/{id} record
read GET record_history collections/{collection}/records/{id}/history list
read GET aggregate_records collections/{collection}/aggregate aggregate
write POST create_record collections/{collection}/records data
write PATCH update_record collections/{collection}/records/{id} data
write PUT upsert_record collections/{collection}/records data Match by id or query.onConflict (unique index fields).
write DELETE delete_record collections/{collection}/records/{id}
write POST batch_records batch batch Run an atomic array of record mutations.
admin POST import_records collections/{collection}/import bulk
read GET download_file files/{collection}/{record}/{filename} binary Use query.thumb for thumbnails.
read GET watch_records realtime stream Wait for the next matching realtime event and disconnect.
read GET auth_methods collections/{collection}/auth-methods
read GET list_external_auths collections/{collection}/records/{id}/external-auths
admin DELETE unlink_external_auth collections/{collection}/records/{id}/external-auths/{provider}
admin POST revoke_tokens collections/{collection}/records/{id}/revoke-tokens
write POST request_verification collections/{collection}/request-verification email
write POST request_password_reset collections/{collection}/request-password-reset email
write POST request_email_change collections/{collection}/request-email-change json Supply newEmail.
read GET get_settings settings
admin PATCH update_settings settings json
read GET settings_warnings settings/warnings
read GET storage_info settings/storage
admin POST clear_thumbnails settings/storage/clear-thumbs
admin POST test_s3 settings/test/s3 optional
admin POST test_email settings/test/email json Supply email, template and optionally collection.
admin POST preview_mail settings/mail/preview json Supply collection and template or subject, body and layout.
admin POST explain_rate_limits settings/rate-limits/explain json Supply method, path and audience.
read GET system_status system/status
read GET list_assets branding/assets
read GET download_asset branding/assets/{id} binary
admin POST upload_asset branding/assets file
admin PATCH rename_asset branding/assets/{id} json Supply name.
admin DELETE delete_asset branding/assets/{id}
read GET sql_info sql
admin POST execute_sql sql sql Owner only. Can modify or destroy data.
read GET list_automations automations
admin POST create_automation automations json Supply name, expression, type, enabled and config. Also handles cron jobs.
admin POST run_automation automations/{id}
admin PATCH update_automation automations/{id} json
admin DELETE delete_automation automations/{id}
admin POST preview_cron cron-preview json
read GET job_runs jobs/runs
read GET list_extensions extensions
read GET extension_settings extensions/settings
admin PATCH update_extension extensions/settings/{name} json Supply values keyed by setting name.
read GET list_team team
read GET current_member team/me
admin PATCH set_member_role team/members/{id} json Supply role (viewer, developer, admin or owner).
admin DELETE revoke_api_key team/keys/{id}
read GET list_templates templates
admin POST create_template templates json Supply name, subject, body and optional sample.
admin POST preview_template templates/preview json Supply subject, body and data.
admin PATCH update_template templates/{id} json
admin DELETE delete_template templates/{id}
admin POST test_template templates/{id}/test json Supply email and optional data.
admin POST send_template templates/{id}/send json Supply to and optional data.
read GET list_backups backups
admin POST create_backup backups optional Optional name must end in .zip.
admin POST upload_backup backups/upload file
admin GET download_backup backups/{key} binary
admin DELETE delete_backup backups/{key}
admin POST restore_backup backups/{key}/restore none Replace installation data and restart. Use the private dashboard for encrypted backups.
read GET list_logs logs list
read GET log_stats logs/stats
read GET get_log logs/{id}
admin DELETE clear_logs logs
read GET list_projects projects
read GET projects_overview projects/overview
admin POST create_project projects json Supply name, superuserEmail and superuserPassword via a trusted client only.
read GET get_project projects/{name}
admin PATCH update_project projects/{name} json Supply hosts as an array.
admin DELETE delete_project projects/{name}
read GET project_settings projects/{name}/settings
admin PATCH update_project_settings projects/{name}/settings json
admin POST restart_project projects/{name}/restart
`;

export const catalog = definitions
  .trim()
  .split('\n')
  .map((line) => {
    const [access, method, name, path, codec = 'none', ...hint] = line.split(' ');
    return { access, method, name, path, codec, hint: hint.join(' ') };
  });
