# What timberfs is for

A store is not a destination but an **interchange**: several ways in, several
ways out, durable in the middle. Most of what follows is a composition of those
two lists rather than a feature of its own.

```
in                              store                       out
──                              ─────                       ───
import      historical files ┐                    ┌─ query / timber-filter   the pipe
append      a pipe           │                    │
mount       a real path      ├─>   app.log      ──┼─ timber-otlp             OTLP/HTTP
forward-intake  Docker, …    │   compressed       │
otlp-intake     OTel, …      ┘   indexed          └─ export                  .timber bundle
                                 retained
```

The README is the feature tour; this is the deployment shapes. Each section is
a situation, the composition that answers it, and why the usual tool doesn't.

## Keep months of logs on the disk you already have

The baseline. zstd at 10–20x, and **retention as a property of the log** rather
than a cron job: the oldest data is dropped continuously from the front, with
no rotate-and-delete seam and no rewrite.

```sh
timberfs create --index --set host=$(hostname) backing/app.log
timberfs set backing/app.log retain_size=50G      # or retain=90d; live, no restart
myapp 2>&1 | timberfs append --into backing/app.log
```

*Why not logrotate + gzip:* a rotated archive is unsearchable without
decompressing it, and rotation buys room by making yesterday expensive to read.
Here the compressed form is the queryable form, and the retention number is
declared once in the manifest instead of enforced by a schedule.

## Answer "what happened at 13:42" across a fleet

Keep one store per host/app and merge them at **read** time. There is no
cluster and no ingest tier to run: chunks interleave by the window they were
WRITTEN in, and each line carries a `path:` prefix naming who logged it. That
interleave is the text view's — a framed answer reads the stores one after
another and claims no order between them (`timberfs-records(5)`, ORDERING),
because across stores only arrival is a key anything is sorted by.

```sh
timberfs query --from 13:42 --to 13:43 collector/host*-app.log
timber-filter --has req-8f3a collector/*.log       # which hosts saw it?
```

A **forest** (`/var/log/timberfs` by default) lets a bare handle stand in for a
path, so `timberfs query nginx` works from anywhere and `timberfs list` shows
what is there. `timberfs forest create /srv/archive` declares another — a
second disk, an archive — and it is the only timberfs command whose argument is
a path: everything else names a store, and a store is found by what it
declares.

*Why not a log cluster:* this answers the two questions that dominate an
incident — a time window, and where an id appears — against files you already
have, with nothing to keep running between incidents.

## Give an application OTLP without touching the application

An app that cannot be instrumented can still be a first-class OTLP log
producer, because the store sits between "writes lines" and "speaks OTLP":

```sh
# 1. get its output into a store — a pipe if it writes stdout,
myapp 2>&1 | timberfs append --into backing/app.log
#    a mount if it insists on a real path
timberfs mount /var/log/myapp-backing /var/log/myapp

# 2. ship it, resumably across restarts
timberfs follower create collector --select '[name=app]' --enable --start \
    -- timber-otlp --endpoint http://collector:4318
```

The shipper reads the standard `OTEL_EXPORTER_OTLP_ENDPOINT` /
`OTEL_EXPORTER_OTLP_HEADERS` environment and takes `--service` and `--resource
k=v` for the resource attributes, defaulting to each store's own labels — so one
follower over a predicate covers every app on the box, each answering for
itself, and `packaging/timberfs-follower@.service` runs it by name.
`--dry-run` prints exactly what would be posted.

*Why not the Collector's `filelog` receiver:* three things the store already
did and a tail cannot.

- **Entry boundaries.** A stack trace is one entry, therefore one LogRecord —
  no per-application multiline regex, the most reliably broken part of a
  filelog pipeline.
- **Both timestamps.** `timeUnixNano` gets the line's own stamp,
  `observedTimeUnixNano` the write time it arrived at. A tail has only the
  second until you configure a parser per format.
- **A buffer with a number on it** — the next section.

What it does *not* do: this is OTLP **logs**. No traces, no metrics, no context
propagation, and the body is the line — see [What this is not](#what-this-is-not).

## Survive a backend outage, and replay the window afterwards

**The store is the send buffer.** A collector's queue is sized by guessing, and
`filelog`'s durability is a cursor into a file whose lifetime belongs to
logrotate; if the backend is gone for an hour and rotation fires, the data is
gone with no way to know how much. Here retention *is* the disconnection
budget: `retain 30d` means the receiver can be gone for thirty days, and the
shipper backs off forever rather than giving up.

Because the data is still there afterwards, any window can be re-sent:

```sh
# the backend ate 14:00–15:00; send it again
timberfs query backing/app.log --records \
    --from '2026-08-11 14:00' --to '2026-08-11 15:00' \
  | timber-otlp --endpoint http://collector:4318

# evaluate or migrate to a candidate backend on real traffic
timberfs query backing/app.log --records --from 2026-08-01 \
  | timber-otlp --endpoint http://candidate:4318
```

A replay is a bounded query piped into the consumer, and deliberately not a mode
of it: it is on the logline axis and a deliberate act rather than a resumable
one, so it holds no position and nothing has to be reset afterwards. Delivery is
at-least-once, as OTLP itself is.

*Why not a collector's persistent queue:* it retains nothing once delivered, so
none of the three moves above exist there — an outage past the queue's size is
loss, and "send it again" has no source to send from.

## Put a full-fidelity tier under an expensive backend

The mirror of the adapter case, for applications that already speak OTLP. Point
them at a collector, fan out: everything to timberfs, the warm subset onward.

```sh
timberfs otlp-intake --forest default --auto-create &
```

```yaml
exporters:
  otlphttp/timberfs: { endpoint: http://127.0.0.1:4318 }
  otlphttp/vendor:   { endpoint: https://ingest.example.com }
service:
  pipelines:
    logs:
      exporters: [otlphttp/timberfs, otlphttp/vendor]
```

Each `ResourceLogs` lands in its own store (routed by `service.name`, or
`--route` something else), resource attributes seeded into its `.bark`, and the
HTTP 200 is sent only once the batch is fsynced into the `.sap` sidecar — so a
sender's retry logic and the store's chunk cadence stay independent.

Two things this inverts:

- **Cost.** Cheap retention normally means *not having* the data. Here the full
  stream stays local and greppable while the per-GB backend sees only what you
  chose to send it.
- **Trace correlation without a trace backend.** Record attributes and any
  `trace_id`/`span_id` trail into the stored line as `k=v`, so
  `timberfs query --has <trace_id>` pulls a trace's log lines out of the token
  index with nothing else running.

To send a *subset* onward from timberfs rather than fanning out at the
collector, filter into the shipper:

```sh
timberfs query --follow --records backing/app.log \
  | timber-filter --records --has ERROR \
  | timber-otlp --endpoint http://collector:4318
```

One caveat, and it is the reason to prefer the collector fan-out for a
permanent feed: a stdin stream is not a store, so it takes no `--cursor` and a
restart does not resume where it stopped. Filtered shipping is at its best for
a window you send on purpose.

## Archive a system's logs without reconfiguring it

Exim writes `mainlog`, `rejectlog` and `paniclog`; Apache writes an access log
beside an error log. None of them can safely be pointed at a pipe — an MTA
whose log write fails defers mail — so timberfs reads the files the producer
keeps writing, and a **set** describes the whole system at once:

```ini
# /etc/timberfs/file.d/exim.conf
DECLARE=index=true retain=90d

[exim-main]
SOURCE=/var/log/exim4/mainlog

[exim-reject]
SOURCE=/var/log/exim4/rejectlog
DECLARE=index=true retain=365d

[exim-panic]
SOURCE=/var/log/exim4/paniclog
DECLARE=index=true retain=365d wal=true
```
```sh
timberfs file-intake exim --check
systemctl enable --now timberfs-file@exim
```

One config, one unit, one process for the system — with the retention policy
stated once and overridden only where it differs, instead of once per file and
free to drift once per file. The section name is the store's name and its
handle, so `timberfs query exim-reject --from 09:00` works from anywhere.

*Why not one unit per file:* it is the same policy written three times, three
units to enable and monitor, and three processes (27.5 MB against 10.6 MB for
the set). The producer is untouched either way — a tail is a reader, so if it
stalls, dies or is upgraded badly, the worst it can do is fall behind.

## Give every service on a host a log without a unit per service

`timberfs socket-intake` listens on one unix socket and writes each connection
to the store of the systemd unit that made it, or of the LXC container it runs
in. Granting a service is one file, which its package can ship; a container
manager writes `/etc/timberfs/socket.d/lxc/<name>.conf` the same way:

```sh
systemctl enable --now timberfs-socket.socket timberfs-socket.service

# /etc/timberfs/socket.d/unit/checkout.service.conf
DECLARE=retain=90d

[audit]
DECLARE=retain=365d
```

The service writes a timberfs-records(5) stream to
`/run/timberfs/intake.sock`, usually through its logging library, and its
entries keep the timestamps it gives them. `timberfs query checkout` then reads
it. A stream that names `channel=audit` in its `stream-start` writes
`checkout-audit`, with its own retention. A producer that writes only plain
text uses a FIFO intake or `file-intake` instead.

A package can create the stores at install time rather than at the first
connection, which is what a seldom-written error log wants:
`timberfs socket-intake-create checkout.service` makes `checkout` and
`checkout-audit` with their declared retention, and leaves any that exist.

*Why not a `timberfs-log@` pair per service:* that is a FIFO, a process and a
`SocketGroup=` drop-in for every producer. Here it is one process, and the
grant file is the access decision: the peer is identified by its unit, which it
cannot change, so a service cannot write another service's store. Restarts
keep the connections, as the FIFO pairs do.

## Take container logs without running a logging stack

`timberfs forward-intake` speaks Fluentd Forward v1 — the protocol Docker's
`fluentd` log driver, Fluent Bit, Fluentd and the fluent-logger clients already
use. One store per tag, minted on sight in the Docker-host mode, and a `chunk`
id is acked only once durable:

```sh
timberfs forward-intake --forest default --auto-create &

docker run --log-driver=fluentd --log-opt fluentd-address=127.0.0.1:24224 \
    --log-opt tag={{.Name}} --log-opt fluentd-async=true \
    --log-opt fluentd-request-ack=true --log-opt fluentd-sub-second-precision=true \
    myimage
```

*Why not the `json-file` driver:* it is uncompressed, unindexed, and its
rotation is a size cap that silently discards. This gives the same containers
compression, a time index and a declared retention, and — composed with the
section above — an OTLP feed they never had to know about.

## Keep the output that arrives when the app's own logging is dead

A container's console carries what nothing else does: boot messages, a JVM's
fatal error log, the last thing a process writes on its way down. Incus keeps
the last 128 KiB of it in a ring buffer that wraps in silence, and reading that
ring is a *destructive drain* — so `incus console --show-log` and any collector
polling it are taking the backlog from each other.

```sh
timberfs incus-intake --forest default --index --retain 7d
```

That attaches to each running instance's live console, drains the ring once
behind it to recover what came before, and follows incus's lifecycle events so
a container started later is tapped too. One store per instance by default,
found by its labels rather than by a name built from them:

```sh
timberfs list --select 'type=console,incus.instance=web01'
timberfs query web01-console --follow
```

*Why not the ring on a timer:* it loses everything between polls whenever more
than 128 KiB accumulates, it takes the backlog away from whoever else looks,
and every line in one poll would share that poll's timestamp — which is the
axis the store is indexed on.

*This is not where an application's own logs should go.* An app that can emit
OTLP should, into `otlp-intake` above: structured, properly timestamped, with
stdout and stderr distinguished, and no exclusivity. The console is the channel
for everything that happens outside its logger's lifetime.

## Move logs between hosts over a protocol you already trust

`timber-otlp` out and `timberfs otlp-intake` in are the same mapping in both
directions: a store shipped out and received back arrives byte for byte. That
makes an edge store and a central store a replication link over an ordinary
standardised protocol — and anything that speaks OTLP (a Collector, a vendor
tier, a queue behind one) can sit in the middle or replace either end.

```sh
# on the central host
timberfs otlp-intake --forest default

# on each edge host
timberfs feed --follow --select '[]' \
    --positions /var/lib/timberfs/edge.positions.json \
    -- timber-otlp --endpoint http://central:4318 --compress gzip
```

Plaintext HTTP only: loopback or a private network, or terminate TLS in a
collector beside it.

**When both ends are timberfs, there is a shorter path.** OTLP's virtue is that
it is not ours — a Collector, a vendor tier or a queue can sit in the middle.
The cost is re-encoding: the edge decompresses and encodes per entry, the centre
decodes and compresses again, to move data that was zstd at both ends. The
native wire skips all of it and copies the compressed chunks:

```sh
# on the central host
timberfs frames-intake --forest default --index --auto-create

# on each edge host — one connection for every store the predicate matches
timberfs frames-send --select '[]' --endpoint central:4319 --follow
```

Nothing is decompressed at either end, so the central store is byte-identical —
`.grain` included, so a `--has` lookup there skips chunks exactly as it does at
the edge. The centre keeps the edge's chunk numbers, its origin and its
IDENTITY, so a chunk answers to the same address on both hosts and one tape does
not answer to two names — which is also how the centre knows where a stream
belongs, no routing label being involved. Only another timberfs can be on the
far end, and only *sealed* chunks ship, so the centre trails the edge by one
chunk flush.

Declare a **retaining follower** and the edge store stops being a hoard. It gets
run by name, and its positions hold the heads back:

```sh
timberfs follower create central --select '[]' \
    --retaining --enable --start \
    -- timber-otlp --endpoint http://central:4318 --compress gzip
timberfs set backing/app.log retain_size=20G retain_unconsumed=true
```

`--select []` is every store on the box, which on an edge machine is usually
what is meant: one forwarder holding everything back until the centre has it,
rather than a unit per store to remember to add. `--retaining` implies
`--follow-from begin`, so nothing a store already holds is skipped.

The native wire carries the same shape from the other end — `timberfs
frames-send --select [] --follow --positions` against a `frames-intake`, which
resumes from the *receiver's* position, so there is no local decision about
where to begin and no way to re-ship a store by getting one wrong. ⚠ But it
cannot hold retention back yet: `retain_unconsumed` reads the follower
registry, and frames want the `chunks` diet a follower does not serve, so a
frames edge store is bounded by `retain_size` alone.

Now the two requirements that hold at once on an edge box are both satisfied.
Keep as little log data there as possible — a breach reaches less of it, and
"shipped off the edge promptly" becomes something you can show rather than
assert — yet never erase what has not landed elsewhere, including across a
network outage. No `retain` window satisfies both at any setting: it is a bet on
how long the link stays down, and the safe bet is the month of hoarding the
requirement exists to avoid. Only delivery can decide, and that is what a
position knows.

What remains on the box after a successful ship is **one chunk**, tunable with
`--chunk-size`/`--flush-age` and with the producer uninvolved — against one
rotation interval for the ship-then-delete pattern this replaces. And the edge
needs **push-only** credentials, which is what `rsync`-with-a-hold cannot offer:
deriving the hold by comparing against the destination means the edge needs read
access to the archive, i.e. a breached frontend holding a key to wherever the
data went.

One caveat about *when* that release happens: retention runs inside a live
writer, so a store whose producer has gone quiet keeps its data until something
prompts it. `timberfs trim` is that prompt, and on an edge box it belongs on a
timer — otherwise "shipped off promptly" holds only while the application is
still talking.

`retain_size` is still required, and is now the disconnection budget outright:
size it as ingest-rate × the outage worth surviving. When it overrides the
follower, the writer says exactly what that cost:

```
app.log: retain_size (20.0 GiB) reached with follower central at chunk 4200
         — dropped chunks 4200..4830 it had not read
```

A shipper that fell outside the window also says so on resume (`GAP — N
chunk(s) were dropped before it read them`) rather than restarting silently from
whatever is now oldest — the same fact from the other side, inferred rather than
exact.

## Forward a whole fleet of stores to one place

A host with fifty stores and one collector used to mean fifty declarations,
fifty units and fifty processes, with the collector's address written out fifty
times and drifting fifty ways. `timberfs feed` takes a **predicate** instead:

```sh
timberfs feed --follow --select '[]' \
    --positions /var/lib/timberfs/collector.positions.json \
    -- my-consumer
```

One process, whatever the store count, and a store created tomorrow is picked up
with no configuration change — the selection is re-resolved on every poll. Each
store keeps its own position, so nothing is re-sent and a restart resumes all of
them.

What the consumer is, is not timberfs's business. It speaks a protocol small
enough for a shell script — hello, then a watermark per store meaning *do not
send me these again* — so a destination timberfs has never heard of is a program
somebody writes, and one on another machine is `-- ssh archive01 my-consumer`,
the contract being two file descriptors.

⚠ The position stays with timberfs, and a consumer only reports: that file is
where the retention floor lives, so a program that could write it could get
retention wrong silently, where one that reports cannot.

## Keep the numbers after the log is gone

⚠ **Experimental** — see `man timberfs`, **tally**.

The log is sized in weeks and the questions asked of it are sized in years:
*was this slower than last quarter, is this error new, what did traffic do
before the incident*. Deriving metrics from the log and keeping them in a store
of their own answers those on 50 MB where the log needed 300 GB — retention
asymmetry is the whole point, and the numbers outlive the lines they came from.

```sh
timberfs query --records apache-access --from '13:00' \
  | timberfs tally --extractor /usr/lib/timberfs/tally.extractors.d \
  | timberfs append --into backing/apache-access-tally.log
```

*Why not ship them to a metrics system:* two things do not survive the trip.
**A metric can be added retroactively** here — an extractor is a reader with a
position, so a rule written today runs over a month of tape, where anything
sampling a live process has only what it was already collecting. And **a sample
cites the log**: each bucket records the span of source tape it counted, so the
spike opens the lines that made it, which no external time series can do.

*What it costs:* a second read of the log, and the discipline that every stored
value must coarsen by addition (or min/max/newest) — so counters are stored as
deltas, durations as `sum`+`count` and histogram buckets, and never as an
average or a percentile. That constraint is what makes any wider bucket the
narrower ones combined.

## Hand an investigation to someone else

A filtered slice, with its provenance, as one self-describing file — queryable
in place, no timberfs deployment on the other end beyond the binary:

```sh
timber-filter --records --has 'tenantId=FOO' backing/app.log --from 13:40 --to 14:10 \
  | timberfs import --records --into case/case.log
timberfs export case/case.log --into case.timber
timberfs info case.timber      # where it came from, and how it was selected
```

*Why not a tarball of greps:* the bundle records the selection that produced
it, so the receiver can tell what was excluded — and it stays a queryable store
rather than becoming a text file.

## What this is not

Named limits, so the compositions above are not read as more than they are.

- **Logs, not telemetry.** No traces and no metrics: `otlp-intake` answers
  `/v1/logs` and 404s the rest, and the shipper emits log records only. An
  application that emits no trace ids still has none.
- **The body is the line.** There is no per-record attribute extraction on the
  way out — no JSON or logfmt field mapping. Resource attributes are per store
  (a store *is* a service), and severity comes from a level word or
  `--severity-regex`. If you need fields parsed into attributes, that is what a
  collector's operators are for; put one downstream.
- **No query language.** Time windows and named predicates, composed with Unix
  pipes. No dashboards and no alerting. Aggregation exists in exactly one place
  and deliberately not in the read path: `timberfs tally` reduces entries to
  buckets when they are extracted, and a reader may then select series and
  combine buckets into wider ones — no `rate()`, no read-time percentile, and
  no expression to write.
- **One writer per store, and data arrives in log order.** `import` stitches
  historical files into order; live ingestion is in order by definition.
- **No TLS on any network path**, and no gRPC on :4317. Loopback or a private
  network; a collector terminates TLS if a sender needs it.
- **No cluster.** A fleet view is a read-time merge of files this machine can
  reach, which is the point — but it is not a distributed system, and it will
  not do what one does.

## See also

- [README](../README.md) — the feature tour and getting started
- [Concepts](concepts.md) — the vocabulary, one line per term, and where each
  is explained
- [Deploying timberfs](deployment.md) — directory layout, systemd units,
  ownership and permissions
- [Design](design.md) — why FUSE, the on-disk format, the semantics table
