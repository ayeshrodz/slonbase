# Privacy

## The software

slonbase sends nothing about you, your data or your installation to anyone. It has no telemetry, no
update check that reports back, and no analytics. The only outgoing connections it makes are the ones
you configure: your PostgreSQL server, your email provider, your S3 storage, your webhooks and your
sign-in providers.

The install script and the apt and dnf repositories are static files; downloading them or the release
archives is logged only by their hosts (GitHub), as for any download there.

## This website

slonbase.com and its documentation count visits with Google Analytics 4, to learn which pages and
which ways of installing people use. This applies to the website only, not to the software.

- **Consent first.** The site asks before using a cookie. Until you accept, storage is denied and
  Google receives only cookieless pings; if you decline, it stays that way.
- **Do Not Track and Global Privacy Control** are honoured: for visitors who send either, the
  analytics script is not loaded at all.
- **What is recorded:** the page, the referring site, your approximate location (country and city,
  from the IP address, which Google does not store in full), the kind of browser and device, and
  events such as which install tab was copied or which download link was followed.
- **Not used:** advertising features, Google signals and user ids. No account or personal details are
  collected, and nothing is combined with other data.
- **Change your mind:** use "Analytics settings" in the footer of the project page, or open
  [slonbase.com/#analytics-settings](https://slonbase.com/#analytics-settings), to choose again.

Google's own description is at <https://policies.google.com/technologies/partner-sites>.

## Questions

Open an issue at <https://github.com/ayeshrodz/slonbase/issues>.
