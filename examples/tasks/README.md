# The `tasks` example

Standalone task scheduling: a `TaskScheduler` on its own, outside the server runtime,
running three tasks on cron schedules as the system principal
`System[tasks-example/tasks]`. Each run gets a fresh `Context`, with a request id of
its own.

When your application runs inside the jenny server runtime, prefer
`JennyServer::schedule`: the server then drives the scheduler alongside the HTTP host,
and runs every task as `System[<service>/tasks]`. With several replicas, give the
scheduler a lease (`tasks.lease` in `JennyServer`, or `TaskScheduler::with_lease`) so
each slot runs on one of them, and mark the work every replica must do itself
`per_replica`; `main.rs` shows both in a comment.

Run it, and stop it with Ctrl-C; runs in progress finish first:

```sh
cargo run --example tasks
```

## Test it

It has no test of its own: the scheduler's tests are in `jenny-core`, and the server's
scheduling is exercised by the `kitchen-sink` and `postgres` examples.
