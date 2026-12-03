# Schedule issue creation

The direct owner can install one issue schedule per instance. Each occurrence creates an ordinary issue pinned to the configured workflow revision, in that revision's initial state. A workflow with an external wait still requires its activation action. The built-in workflow is the default when the revision is omitted.

For example, create an issue at 09:00 each weekday in New York.

```sh
shunt schedule create --expression '0 9 * * 1-5' --timezone America/New_York --task 'Review the project queue'
shunt schedule show
```

Use five numeric fields for minute, hour, day of month, month and day of week. Lists, ranges, steps and wildcards are supported. Restricted day-of-month and day-of-week fields use OR. The timer evaluates UTC instants in the declared IANA time zone. A nonexistent local time has no occurrence. Each instant in a repeated local minute is eligible once.

The schedule uses non-overlap. A prior manual or automatic occurrence must have reached a terminal workflow state and released its run reservation and exact stop hold. A due minute during overlap gets a durable `skipped_overlap` receipt. A fresh manual request during overlap returns HTTP 409 and can be retried later. Each accepted request or due instant commits its receipt and issue together. Read an automatic receipt by UTC epoch minute. Replay a manual request with the same UUID to retrieve its issue.

```sh
shunt schedule receipt "$utc_minute"
shunt schedule trigger --request-id "$request_uuid"
shunt schedule set pause --base-revision "$revision"
```

Use the revision from `shunt schedule show` for `enable`, `disable`, `pause` and `resume`. A fresh trigger requires an enabled, unpaused schedule and released restore hold. An accepted request remains readable while any of those controls inhibit work. Manual requests leave the timer cursor unchanged.

Starting the server or resuming automation anchors the timer at the current minute or its existing later floor. During continuous operation, a forward clock jump considers only the observed minute. Backward corrections cannot repeat a recorded instant. Restore activation reanchors the timer in the same transaction that releases dispatch. See [offline database maintenance](offline-backup.md).
