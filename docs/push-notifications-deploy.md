# Deploying push notifications

What it takes to turn web push on in production, in the order it has to happen.
Four repos are involved and two secrets, so the shape of this is: generate a
key locally, put it and the job token on the host, release both applications,
install the timer that sends reminders, then prove on a real phone that a
notification arrives.

Two reminders are sent once this is in place — a survivor pick still to make,
and a roster pool's change day. See "What is sent, and when" at the bottom.

## 0. Commit what is not committed

The feature does not work in halves, and one of the halves is easy to leave
behind.

```bash
# frontend-pool-nhl — public/sw.js is a new, untracked file. Everything else is
# staged, so a commit that forgets it ships a push feature with no worker to
# receive on: the browser's `register` 404s and notifications silently never
# arrive.
cd ~/Documents/dev/shad-cn-frontend-pool-nhl/frontend-pool-nhl
git status --short         # confirm public/sw.js is no longer `??`
git add public/sw.js src/lib/push.ts src/lib/push-api.ts src/lib/push.test.ts \
        src/lib/client-api.ts src/lib/client-api.test.ts src/lib/survivor-api.ts \
        src/components/push-notifications-card.tsx \
        src/components/push-notifications-card.test.tsx \
        src/app/\[locale\]/profile/page.tsx src/proxy.ts \
        src/messages/en.json src/messages/fr.json

# backend-pool-nhl — the push crate, the reminders, the job token, the router
# wiring. Several of these are new files, so check nothing is left as `??`.
cd ~/Documents/dev/backend-pool-nhl
git status --short
```

`src/proxy.ts` matters as much as the worker. Its matcher names `sw.js`
explicitly so the locale proxy cannot rewrite it; a worker script that answers
with a redirect to `/en/sw.js` is refused outright by every browser, and the
symptom is notifications that never arrive with nothing in the console.

## 1. Generate the signing keypair

VAPID is one P-256 keypair. Only the private half is configured anywhere — the
server derives the public half from it at startup, so the key the browser
subscribes with cannot drift out of step with the key the notification is
signed by.

```bash
cd ~/Documents/dev/backend-pool-nhl
cargo test -p poolnhl_infrastructure --test push_service_mongo -- \
  --ignored --nocapture generate_a_vapid_keypair
```

It needs no database and no network — 32 bytes from `/dev/urandom`, checked by
deriving the public key from them. It prints:

```
APP_PUSH__PRIVATE_KEY=<43 characters of base64url>
public key (derived, nothing to configure): <87 characters>
```

Put the private key in your password manager now. It is the only thing on this
page that is a secret, it is not recoverable, and replacing it costs every
subscriber a manual re-enable (see "Rotating the key"). The public key is
printed so you can recognise it later in `/push/config`; nothing is configured
with it.

If the derive fails ("the random bytes were not a valid P-256 scalar"), run it
again — a handful of 32-byte strings are not valid scalars.

## 2. Choose the subject

The VAPID `sub` claim tells a push service who to contact about traffic it is
being sent. Apple's gateway **refuses a token without one**, and the failure is
invisible from here: Android and desktop work while every iPhone and iPad
silently receives nothing.

Use the site URL:

```
APP_PUSH__SUBJECT=https://slapshot.xyz
```

A `mailto:` address is the other accepted form, but it is sent to Google, Apple
and Mozilla on every notification — the site URL says the same thing without
handing a personal address to three third parties.

The backend logs a warning at startup when this is unset. It is the one
configuration mistake here that produces a half-working feature rather than a
visibly broken one, which is why it is loud.

## 3. Put the key on the host

`.env` in `/srv/slapshot` is gitignored and host-local, so it does not arrive
with a `git pull` — it is edited in place, once.

```bash
ssh ubuntu@147.15.146.89
cd /srv/slapshot
cat >> .env <<'ENV'
PUSH_PRIVATE_KEY=<the 43-character key from step 1>
PUSH_SUBJECT=https://slapshot.xyz
ENV
chmod 600 .env   # if it is not already
```

Then add the two variables to the `backend` service in `docker-compose.yml`,
**in the deploy repo and committed**, next to `APP_JOBS__TOKEN`:

```yaml
      # The VAPID key web push notifications are signed with. Generated once
      # with the one-off in backend-pool-nhl
      # (crates/poolnhl_infrastructure/tests/push_service_mongo.rs) and kept in
      # .env on the host; only the private half is configured, because the
      # server derives the public key the browser subscribes with from it.
      #
      # Soft `:-` for the same reason as APP_JOBS__TOKEN: compose interpolates
      # this file on every command, and a host without the variable should come
      # up with notifications off rather than not come up. A blank key reads as
      # "this deployment does not do push" — the endpoints refuse, the profile
      # screen says notifications are not set up, and nobody is asked for
      # permission that could never be used.
      APP_PUSH__PRIVATE_KEY: ${PUSH_PRIVATE_KEY:-}
      # The VAPID `sub` claim. Apple refuses a token without it, so an unset
      # value means iPhones and iPads silently receive nothing while everything
      # else works; the backend warns about this at startup.
      APP_PUSH__SUBJECT: ${PUSH_SUBJECT:-}
```

Never put the key itself in `docker-compose.yml` — that file is in git.

The deploy repo currently has uncommitted changes of its own, including the
`APP_JOBS__TOKEN` block the survivor auto-settle timer depends on. The host
reads this file from git, so commit and push before step 4 or the host never
sees either variable:

```bash
cd ~/Documents/dev/deploy-pool-nhl
git status --short
git add docker-compose.yml README.md ORACLE-SETUP.md .gitignore
git commit && git push
```

## 4. Release the backend

Publishing a GitHub release in `backend-pool-nhl` builds both architectures,
moves `:latest`, then over SSH runs `docker compose pull backend && docker
compose up -d backend` in `/srv/slapshot`.

That deploy job does **not** `git pull`, so the compose change from step 3 has
to be picked up by hand — one command, and `up -d` recreates the container
because its environment changed:

```bash
ssh ubuntu@147.15.146.89 'cd /srv/slapshot && git pull && docker compose up -d backend'
```

Setting the variables before the new image is released is safe: an older
backend ignores unknown settings, and `push` is `#[serde(default)]`, so nothing
fails to parse.

## 5. Release the frontend

Publish a GitHub release in `frontend-pool-nhl`. The image copies `public/`, so
this is what puts `sw.js` on the host; its deploy job waits on the container's
healthcheck and rolls back on its own if the new image does not serve.

No new frontend environment variable, and no Caddy change: `/sw.js` falls
through to the catch-all `handle { reverse_proxy frontend:3000 }`, and Next
serves it from `public/`.

## 6. Turn on the reminders

Reminders are sent by a job endpoint, `POST /api-rust/push/send-reminders`, which
a systemd timer on the host calls every half hour. It has no account to sign in
with, so it presents the jobs' shared secret instead — the same
`APP_JOBS__TOKEN` the survivor auto-settle timer is meant to use, so there is one
secret for every job rather than one each.

**The token.** The compose mapping (`APP_JOBS__TOKEN: ${SURVIVOR_JOBS_TOKEN:-}`)
is part of the deploy repo's uncommitted change from step 3. The value goes in
`.env`, once — skip this if the host already has one:

```bash
ssh ubuntu@147.15.146.89 'cd /srv/slapshot \
  && grep -q "^SURVIVOR_JOBS_TOKEN=" .env \
  || echo "SURVIVOR_JOBS_TOKEN=$(openssl rand -hex 32)" >> .env \
  && docker compose up -d backend'
```

Hex rather than base64 so the value has no `+`, `/` or `=` to trip over in an
`Authorization` header or a systemd `EnvironmentFile`. A blank or missing token
means "this deployment runs no jobs": the endpoint refuses everybody with 401.

**The timer.** Two units beside `survivor-settle.*` in `script-pool-nhl`'s
`deploy/systemd/`. They are written here rather than added there because that
repo was outside this change; drop them in as they are.

`push-reminders.service`:

```ini
# Send every reminder that is due: survivor picks still to make, roster pools'
# change days.
#
# Like survivor-settle, this runs no container. It asks the backend, because
# who is due is the pools' own rules, and records what it sent so a reminder
# goes out once however often this runs.
[Unit]
Description=Send due pool reminders as push notifications
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot

# SURVIVOR_JOBS_TOKEN, the same value the backend reads as APP_JOBS__TOKEN.
EnvironmentFile=/srv/slapshot/.env

# Through Caddy, the same door a browser uses. -f so a refusal or an error
# fails the unit and shows in `systemctl --failed`; the body is what the run
# did, and lands in the journal.
ExecStart=/usr/bin/curl -fsS --max-time 240 \
    -X POST \
    -H "Authorization: Bearer ${SURVIVOR_JOBS_TOKEN}" \
    https://slapshot.xyz/api-rust/push/send-reminders

TimeoutStartSec=300
```

`push-reminders.timer`:

```ini
# Every half hour, around the clock.
#
# A survivor reminder is due from three hours before a date's first game, and
# a roster day from noon the day before — so half-hourly lands each within
# thirty minutes of when it should, and a run with nothing due costs a couple
# of database queries. Nothing is sent twice: each reminder is recorded as it
# goes out.
[Unit]
Description=Send due pool reminders every half hour

[Timer]
OnCalendar=*:00/30
# A reboot across a reminder window should not skip it.
Persistent=true
Unit=push-reminders.service

[Install]
WantedBy=timers.target
```

Install and start it on the host:

```bash
sudo cp push-reminders.service push-reminders.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now push-reminders.timer
```

**Not `survivor-settle.timer` yet.** `script-pool-nhl`'s README already lists
it in the same `enable --now` line, but the endpoint it calls
(`/settle-due-survivor-weeks`) lives in the backend's `stash@{0}`, not in what
this release ships. Enabled before that work lands, it fails every hour with a
404.

## 7. Verify, in this order

Each of these fails differently, so check them in sequence rather than going
straight to a phone.

```bash
# 1. The server has a key. 87 characters, matching what step 1 printed.
curl -s https://slapshot.xyz/api-rust/push/config
# {"public_key":"B..."}   — `null` means the key did not reach the container

# 2. The worker is served, and is not redirected. 200, application/javascript.
curl -sI https://slapshot.xyz/sw.js | head -5
# a 307 to /en/sw.js means the proxy matcher in src/proxy.ts did not ship

# 3. What the backend said at startup.
ssh ubuntu@147.15.146.89 'cd /srv/slapshot && docker compose logs backend | grep -i push'
# "push notifications are on"                     — good
# "no push key configured"                        — step 3 did not land
# "APP_PUSH__SUBJECT is not set"                  — fix before trusting iOS
# "is not a base64url P-256 private key"          — the value is mangled
```

And the reminder job, by hand rather than waiting for the timer:

```bash
ssh ubuntu@147.15.146.89 'sudo systemctl start push-reminders.service \
  && journalctl -u push-reminders -n 5 --no-pager'
# {"push_configured":true,"survivor_pick":{"due":0,...},"roster_day":{...}}
# a 401 in the journal means the token in .env and the backend's differ
```

Each kind's tally says what happened to everybody who was due: `sent`,
`already_sent` (an earlier run did), `opted_out` (their switch is off),
`no_device` (never turned notifications on — left unrecorded, so they are still
reminded if they do before the window closes) and `failed` (every device
refused — also left unrecorded, so the next run tries again).

Then on a real device, which is the only thing that proves delivery:

1. Open `https://slapshot.xyz/en/profile` signed in. The notifications card
   should offer **turn on** rather than an explanation.
2. Turn them on, accept the browser prompt, press **send test**. The
   notification should arrive within a second or two; tapping it should focus
   the app rather than open a second window.
3. On an iPhone or iPad, **Add to Home Screen first** and open the installed
   app. iOS grants push to an installed web app only — in Safari the card says
   so instead of offering a switch, which is correct and not a bug. This is
   also the one case that proves the subject from step 2 is right.
4. Android Chrome and a desktop browser need no install.

A test that answers `sent: 0, expired: 1` means the subscription was stale and
has now been deleted — turn notifications off and on again and retest.

## 8. Troubleshooting

| What you see | What it is |
| --- | --- |
| Card says notifications are not set up | `/push/config` returned no key — the variable did not reach the container. `docker compose exec backend env \| grep APP_PUSH` |
| Backend will not start, panics about indexes | The unique index on `push_subscriptions.endpoint` could not be built. It is fatal only when a key is configured, because without it a browser re-subscribing gives everybody duplicate notifications. Check mongo is healthy. |
| Works everywhere except iPhones | `APP_PUSH__SUBJECT`. Apple refuses a VAPID token with no `sub`. |
| 401 on subscribe | The bearer token, not push — the account comes from the JWT and never from the body. |
| Notifications arrive two or three times | The unique index is missing; see above. |
| "Already registered twenty devices" | `MAX_SUBSCRIPTIONS_PER_USER` is 20 per account. A device that re-subscribes replaces its own row and does not count again. |
| Reminder job fails with 401 | `SURVIVOR_JOBS_TOKEN` in `.env` is missing, blank, or not what the running backend was started with — the backend reads it at startup, so `docker compose up -d backend` after changing it. |
| Somebody expected a survivor reminder and got none | In the journal's `survivor_pick` tally: `opted_out`, `no_device`, or not counted at all — which means they had picked, were eliminated, or had no team left they could pick. Reminders go out only from three hours before the date's first game, and not at all if the league's schedule could not be read (the run then fails, so it shows). |
| Subscribe refused with a complaint about the endpoint | The allowlist in `poolnhl_interface/src/push/model.rs`. Only Google, Apple, Mozilla and Microsoft push hosts are accepted, because the endpoint is client-supplied and the server makes a request to it. A new browser vendor needs a line added there. |

## 9. Turning it off, and rotating the key

To turn push off, blank `PUSH_PRIVATE_KEY` in `/srv/slapshot/.env` and
`docker compose up -d backend`. The endpoints refuse, the profile card says
notifications are not set up, and no stored subscription is touched — putting
the same key back resumes delivery.

Rotating is more expensive, so do it only if the key leaks. Every subscription
in the browser was created against the old public key, and a browser will not
re-subscribe with a different one while it holds the old subscription — those
people have to turn notifications **off and then on** before anything reaches
them again. After replacing the key, clear the dead rows so the sender is not
retrying them:

```bash
ssh ubuntu@147.15.146.89 'cd /srv/slapshot \
  && docker compose exec -T mongo mongosh hockeypool \
       --quiet --eval "db.push_subscriptions.drop()"'
```

The index is rebuilt on the next backend start.

## What is sent, and when

**Survivor pick.** On a survivor date, from three hours before its first game
until its last game starts, to every participant still alive who has no team
picked and still has one they could pick. Somebody whose remaining teams have
all started, or who has used every team playing that day, is not told —
there is nothing they could do. Spots an organiser keeps for people without an
account are counted against the pool's owner, in one notification: "You and 2
spots you manage have no team picked for today."

**Roster day.** For a roster pool under way, when one of its roster
modification dates opens — noon the day before, since a change filed from then
until noon on the date counts for it. To every participant with an account,
and to the owner once on behalf of the spots they keep. The text says whether
the deadline is noon today or noon tomorrow.

Both: once per person, pool and date; written in each device's own language;
tapping one opens the pool. Anybody can turn either kind off on the profile
card, and the choice covers all their devices.

Not sent, and not built: an elimination notice, settlement results, trades.
Each would be one more kind beside these two — a rule in the pool type that
says who is due, a line of text per language, a switch on the card.
