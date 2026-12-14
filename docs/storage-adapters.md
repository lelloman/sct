# Payload adapters

Local settings: `directory` (existing private service-owned directory) and optional
`headroom_bytes`. Publication verifies a bounded object, writes an exclusive
same-directory temporary file, fsyncs it, hard-links without replacement, removes
the temporary name, then fsyncs each directory up to the storage base. Retries
verify existing bytes. Correctness requires filesystem/hardware fsync guarantees
and no external path/symlink substitution. Capacity probes use statvfs available
bytes minus headroom in addition to catalog pool reservations. Map directories
on the same volume into one capacity pool.

Local `layout` (`files`, the default, or `segments`) chooses where new objects go.
One file per object costs a network filesystem several synchronous round trips per
object; on farlab's NFS share that held uploads to about 5 objects a second.
`segments` appends objects to `segments/<sequence>-<suffix>.seg` files instead:
a record is a self-describing header (object path, length, truncated SHA-256)
followed by the bytes. One writer thread per process appends a batch of
concurrent writes, `fdatasync`s once, and only then acknowledges every write in
it. A segment closes at 256 MiB and gets a `.idx` index; indexes are rebuilt from
segment headers when missing or damaged, and loading writes nothing, so a
read-only mount can be opened for recovery. Deletion appends a tombstone record,
and a tombstone outranks any record of its generation. While writes are idle,
compaction copies the live records and tombstones of a closed segment that is at
least 30% dead into the open one, syncs, then removes the old files.

Objects stored as files stay where they are: a destination with a `segments`
directory reads segments first and files second, whatever `layout` says, and
deleting a file object also writes its file tombstone. Nothing has to be
migrated. Releases without `layout` reject the setting and refuse to start
rather than write beside segments they cannot read. Keep `segments` when a
destination has them; the in-memory index costs about 200 bytes per object.

S3 settings: `endpoint`, `bucket`, `region`, `access_key_env`, `secret_key_env` and
optional `session_token_env`. Secrets resolve privately at adapter opening.
Endpoints must use HTTPS except loopback HTTP for integration fixtures. Path-style
addressing uses generation-specific ASCII keys. Requests use SigV4 and conditional
If-None-Match PUT; a success/conflict is followed by verified GET before acknowledgment.
ETags never prove SHA-256. Redirects are disabled to keep signed credentials at the
configured endpoint. Standard metadata/write/delete requests have a 120-second
overall timeout; download bodies instead use the root read policy budgets.
Configure a catalog capacity budget; remote free space is unknown.

S3 v1 supports only never-versioned buckets without Object Lock. First I/O checks
bucket configuration and fails closed if permissions prevent inspection. Suspended
versioning is also unsupported because old versions may still occupy storage.
Do not enable versioning/lock or external lifecycle rules while serving a root.
The provider must honor strong read-after-write/delete behavior. Provider durability
is documented, not certified by an operational probe. Objects are at most 4 MiB,
so multipart uploads and their separate abort/accounting semantics are unnecessary.

`./scripts/test-s3` runs conformance against disposable pinned MinIO; it also checks
corruption, bad credentials and versioned-bucket rejection. This is S3-compatible
qualification, not a claim of testing AWS infrastructure.

Protocol references: [AWS conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html)
and [SigV4 signing](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html).

Recovery fencing: deleting a generation replaces its payload with a durable empty
object tombstone instead of removing the key. Late conditional writes then fail
rather than resurrecting payload after capacity was released. These zero-payload
markers and catalog copy tombstones are never reused; their metadata belongs to
the configured pool overhead. A recovery retry uses a new generation. Local
storage syncs the replacement and directory; S3 uses a zero-byte PUT.
