# Runbook: checkout-api deploy and rollback

Owner: Payments platform team. Last reviewed: 2 December 2026.

This runbook covers a routine deploy of `checkout-api`, the checks to make while it rolls out, and how to roll back. It assumes you have cluster access and are on call or paired with someone who is.

## Before you start

- Confirm the release notes list no database migration marked "blocking". A blocking migration needs the separate migration runbook.
- Check that no other deploy to the payments namespace is in progress.
- Tell the #payments-ops channel that you are starting, with the version number.
- Do not deploy between 11:30 and 13:30 or after 16:00 on a Friday. Order volume is highest then, and a bad deploy costs the most.

## Deploy

1. Tag the release and let the pipeline build the image. The pipeline posts the image digest in the channel when it is done.
2. Start the rollout at 10% of traffic:

```
deployctl rollout start checkout-api --version 4.18.2 --canary 10
```

3. Watch the canary for 10 minutes. The canary is healthy when all three of these hold:

| Signal | Healthy | Where to look |
|---|---|---|
| Error rate (5xx) | below 0.5% | "Checkout overview" dashboard, top left |
| p95 latency | p95 latency < 400 ms | same dashboard, second row |
| Payment success | within 1 point of the stable pods | "Payments funnel" dashboard |

4. If the canary is healthy, continue to 50%, wait 5 minutes, then go to 100%:

```
deployctl rollout step checkout-api --canary 50
deployctl rollout step checkout-api --canary 100
```

5. Post the final status in the channel.

## What to watch for

The most common failure is a slow start, not an outright crash. New pods need to warm their connection pool to the ledger service, and for the first 60 to 90 seconds p95 latency can sit above the threshold. That on its own is not a reason to roll back. If latency has not settled after 3 minutes, treat it as a real problem.

The second most common failure is a configuration mismatch: the new version expects a setting that only exists in staging. This shows up as pods restarting in a loop. You will see it within the first minute.

> If you are unsure whether what you see is normal, stop the rollout where it is and ask. A paused canary at 10% is safe to leave for an hour.

## Rollback procedure

Roll back if the error rate stays above 2% for 5 minutes. Also roll back at once if payment success drops by more than 3 points, whatever the error rate says.

1. Stop the rollout and send all traffic back to the previous version:

```
kubectl rollout undo deployment/<service-name> -n payments
```

2. Confirm the old pods are serving. All pods should report the previous version within 2 minutes:

```
deployctl status checkout-api
```

3. Check the dead-letter queue for payment events that failed during the bad window, and replay them once the old version is stable:

```
deployctl dlq replay payments-events --since 30m
```

4. Open an incident if customers were affected for more than 5 minutes, and page the engineering manager on call.

A rollback does not undo database migrations. Non-blocking migrations are written so that the previous version keeps working against the new schema; if that turns out not to be true, escalate to the database on-call instead of trying to reverse the migration by hand.

## After a rollback

- Leave the failed version tagged; do not delete the image. The team will need it to reproduce the fault.
- Write a short timeline in the incident document while it is fresh: when you started, what you saw, when you rolled back.
- Do not retry the deploy on the same day unless the cause is understood and fixed.

## Contacts

- Payments platform on call: pager rotation "payments-primary"
- Database on call: pager rotation "db-primary"
- Ledger service team: #ledger-help

## Change history

- 2 December 2026: raised canary watch time from 5 to 10 minutes after the November incident.
- 14 September 2026: added the dead-letter replay step.
- 3 June 2026: first version.
