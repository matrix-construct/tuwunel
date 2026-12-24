# Storage providers

Tuwunel stores media through a configurable provider layer that abstracts over
local filesystem and S3-compatible object storage. Multiple providers can be
active simultaneously, which enables zero-downtime migrations.

## Default storage

Without any explicit configuration, Tuwunel stores media in a subdirectory
called `media/` inside your `database_path`. This is represented internally
as the implicit provider named `"media"`.

```toml
# These are the effective defaults — no configuration required
[global.media]
storage_providers = ["media"]
store_on_providers = []
```

When `store_on_providers` is empty, all providers in
`storage_providers` receive new uploads. With only the implicit
`"media"` provider active, this is simply the local filesystem.

## Configuring providers

Providers are declared as TOML sections named
`[global.storage_provider.<NAME>.<brand>]`, where `<NAME>` is the identifier
you reference in `storage_providers`, and `<brand>` is `local`,
`s3` or `gcs`. For container deployments (Docker Compose, Podman, Kubernetes) where
mounting a configuration file is inconvenient, use
[environment variables](#environment-variables) instead.


### Local filesystem

```toml
[global.storage_provider.media.local]
base_path = "/var/lib/tuwunel/media"
create_if_missing = false
delete_empty_directories = true
startup_check = true
```

| Field | Default | Description |
|---|---|---|
| `base_path` | required | Absolute path to the storage directory. The directory must exist, or Tuwunel does not start, unless `create_if_missing` is `true`. |
| `create_if_missing` | `false` | Create the directory if it does not exist. It is off by default so that a mistyped path stops startup instead of creating a new directory in the wrong place. |
| `delete_empty_directories` | `true` | Remove directories that become empty after a file is deleted. |
| `startup_check` | `true` | Check at startup that the directory is accessible. A passing check logs `Connected to storage provider`. A failing check logs `Failed to connect to storage provider`, and the server keeps running. Skipped in maintenance mode (`--maintenance` or `--read-only`). |

### S3 and S3-compatible storage

```toml
[global.storage_provider.media_on_s3.s3]
bucket = "my-matrix-media"
region = "us-east-1"
key    = "AKIAIOSFODNN7EXAMPLE"
secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
```

Alternatively, supply an S3 URL in place of `bucket`. An `s3://` URL sets only
the bucket and its path is ignored, so set an object prefix with `base_path`:

```toml
[global.storage_provider.media_on_s3.s3]
url       = "s3://my-matrix-media"
base_path = "prefix"
key       = "AKIAIOSFODNN7EXAMPLE"
secret    = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
```

#### S3 configuration reference

| Field | Default | Description |
|---|---|---|
| `url` | none | S3 URL such as `s3://bucket`, or an AWS `https://` bucket URL. An `s3://` URL sets only the bucket and its path is ignored; an `https://s3.<region>.amazonaws.com/<bucket>` or `https://<bucket>.s3.<region>.amazonaws.com` URL also sets the region, and a Cloudflare R2 URL sets it to `auto`. Values from the URL override `bucket` and `region`. Use `base_path` for an object prefix. |
| `bucket` | none | Bucket name. |
| `region` | `us-east-1` | AWS region where the bucket resides. |
| `key` | none | IAM Access Key ID. |
| `secret` | none | IAM Secret Access Key. Not logged or serialized. |
| `token` | none | Session token for temporary credentials. Not logged or serialized. |
| `base_path` | none | Path prefix inside the bucket. All objects are stored under this prefix. |
| `endpoint` | none | Override the S3 endpoint URL. Required for self-hosted S3-compatible services such as MinIO or DigitalOcean Spaces. A dual-stack AWS or Cloudflare R2 `url` sets its own endpoint, which overrides this one. |
| `multipart_threshold` | `100 MiB` | Files at or above this size use the S3 multipart upload API. Accepts SI/IEC unit strings. |
| `kms` | none | SSE-KMS key ARN for server-side encryption. |
| `use_bucket_key` | none | Enable S3 Bucket Keys for KMS encryption. Should match the bucket setting. |
| `use_vhost_request` | none | Turn virtual-hosted-style requests on or off. A virtual-hosted AWS `url` (`https://<bucket>.s3.<region>.amazonaws.com`) turns them on regardless. |
| `use_https` | `true` | Require HTTPS. Set `false` only for local development with HTTP-only test endpoints. |
| `startup_check` | `true` | Contact the bucket at startup to check the connection. A passing check logs `Connected to storage provider`. A failing check logs `Failed to connect to storage provider`, and the server keeps running. Set `false` if the provider may be unavailable during startup. Skipped in maintenance mode (`--maintenance` or `--read-only`). |

### Google Cloud Storage

```toml
[global.media]
storage_providers = ["media_on_gcs"]

[global.storage_provider.media_on_gcs.gcs]
bucket = "my-matrix-media"
```

This selects GCS for media storage. Credentials resolve from the environment and
fall back to the instance metadata server, so on Google Kubernetes Engine or
Compute Engine the server can authenticate as the attached service account with
no exported key material. Grant that service account
`roles/storage.objectAdmin` on the bucket, or equivalent object permissions.

Use this rather than pointing the `s3` provider at
`https://storage.googleapis.com`. The S3-interoperability endpoint accepts only
HMAC keys, which are service-account keys, so it cannot use an attached service
account. The `constraints/iam.disableServiceAccountKeyCreation` policy prevents
creating the new service-account keys that this setup would require.

An object prefix is set separately, with `base_path`:

```toml
[global.storage_provider.media_on_gcs.gcs]
bucket    = "my-matrix-media"
base_path = "prefix"
```

A `gs://bucket/path` URL is not accepted here, because the path component would
not be applied as a prefix.

#### GCS configuration reference

| Option | Default | Description |
|---|---|---|
| `bucket` | None | Bucket name. Required; an unset bucket disables the provider. |
| `base_path` | None | Object prefix within the bucket. Alias: `path`. |
| `service_account_path` | None | Path to a service account key file. Leave unset to use the environment, which on GCE/GKE ends at the metadata server, the keyless and recommended configuration. |
| `application_credentials_path` | None | Path to an application default credentials file. Only service-account and authorized-user documents are recognized. |
| `multipart_threshold` | 100 MiB | Upload size above which multipart upload is used. |
| `multipart_part_size` | 10 MiB | Size of each part within a multipart upload. |
| `startup_check` | true | Contact the provider at startup. A passing check logs `Connected to storage provider`. A failing check logs `Failed to connect to storage provider`, and the server keeps running. The check lists the bucket, so it requires `storage.objects.list`, passes on an empty bucket, and proves neither write nor delete. Skipped in maintenance mode (`--maintenance` or `--read-only`). |

Do not combine `service_account_path` with `GOOGLE_SERVICE_ACCOUNT_KEY`. The
storage client rejects a service account key file and an inline key together.
Service account credentials from the environment take priority over
`application_credentials_path`.

Media redirects (`media_allow_redirect`) also work without a key. With no
private key configured, signing goes through the IAM `signBlob` API, where
Google holds the key. That path additionally needs the IAM Service Account
Credentials API enabled and `iam.serviceAccounts.signBlob` on the service
account.

#### Self-hosted S3-compatible services

For MinIO, DigitalOcean Spaces, Cloudflare R2, and similar services, set the
`endpoint` field and disable virtual-hosted-style requests if required:

```toml
[global.storage_provider.media_on_s3.s3]
endpoint         = "https://minio.example.com:9000"
bucket           = "matrix-media"
region           = "us-east-1"
key              = "minioadmin"
secret           = "minioadmin"
use_vhost_request = false
```

### Environment variables

The variable name is built from four parts joined by `__` (double underscore):

```
TUWUNEL_STORAGE_PROVIDER__<NAME>__<brand>__<FIELD>
```

- **`TUWUNEL_STORAGE_PROVIDER`**: a fixed prefix that maps to
  `[global.storage_provider]`.
- **`<NAME>`**: the provider name you reference in `storage_providers`
  (e.g., `MEDIA`, `MEDIA_ON_S3`).
- **`<brand>`**: the provider type, `LOCAL`, `S3` or `GCS`.
- **`<FIELD>`**: the field name from the tables below, uppercased.

#### Local filesystem example

```env
TUWUNEL_STORAGE_PROVIDER__MEDIA__LOCAL__BASE_PATH="/var/lib/tuwunel/media"
TUWUNEL_STORAGE_PROVIDER__MEDIA__LOCAL__CREATE_IF_MISSING="false"
```

#### S3 example

```env
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__BUCKET="my-matrix-media"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__REGION="us-east-1"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__KEY="AKIAIOSFODNN7EXAMPLE"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__SECRET="wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
```

#### GCS example

```env
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_GCS__GCS__BUCKET="my-matrix-media"
```

No credential variables: on GCE/GKE the attached service account is used.

#### Self-hosted S3-compatible example

```env
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__ENDPOINT="https://minio.example.com:9000"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__BUCKET="matrix-media"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__REGION="us-east-1"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__KEY="minioadmin"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__SECRET="minioadmin"
TUWUNEL_STORAGE_PROVIDER__MEDIA_ON_S3__S3__USE_VHOST_REQUEST="false"
```

The `storage_providers` and `store_on_providers` lists belong to the
`[global.media]` section, so their variables join the section and the setting
with a double underscore, using TOML array syntax:

```env
TUWUNEL_MEDIA__STORAGE_PROVIDERS='["media", "media_on_s3"]'
TUWUNEL_MEDIA__STORE_ON_PROVIDERS='["media_on_s3"]'
```

## Expiring old media

Do not set an expiration (lifecycle) rule on a bucket that holds Tuwunel's
media. Tuwunel names each object by a hash and sets no tags on it, so a rule
cannot tell a user or room avatar from any other file.

Tuwunel does not notice when an object disappears. The database keeps its
record of the file, and requests for it through the authenticated media
endpoints answer 404. What you lose depends on the file:

- A local upload is lost for good.
- Remote media that was already cached is not downloaded again from its
  origin server. The exception is the legacy unauthenticated endpoints. When
  `allow_legacy` under `[global.media]` enables them and `freeze_legacy` is
  left `true`, a request there that allows remote media asks the origin again,
  if the server permits downloads from that origin. Tuwunel stores the file if
  the origin answers.

To make Tuwunel download a lost remote file again, delete its record in the
admin room. Run `!admin media delete --mxc <mxc_uri>` for one file, or
`!admin media delete-all-from-server <server_name>` for every record from one
server (see [Media management](management.md)). The next request fetches the
file again.

To expire old media, have Tuwunel delete it. A scheduled job can call the two
endpoints below with an admin's access token. Both take `before_ts`, a Unix
time in milliseconds, and compare it with an object's modification time in
storage.

- `POST /_synapse/admin/v1/media/delete?before_ts=<ms>` permanently deletes
  local uploads. It checks only the object of each upload's original file and
  skips an upload whose original is already missing. By default it keeps
  every room's avatar and each local user's current avatar.
- `POST /_synapse/admin/v1/purge_media_cache?before_ts=<ms>` deletes cached
  remote media. It checks the original and each stored thumbnail separately,
  skipping any whose object is missing. When any one of them is old enough,
  it deletes the whole file with every thumbnail, a newer original included.
  Tuwunel downloads it again when someone requests it.

## Migrating to a new storage provider

To migrate from local storage to S3 (or between any two providers) without
downtime:

**Step 1**: Add the new provider and list both in `storage_providers`. Send
new writes only to the new one with `store_on_providers`. Then restart Tuwunel,
because a configuration reload refuses a new provider section:

```toml
[global.media]
storage_providers  = ["media", "media_on_s3"]
store_on_providers = ["media_on_s3"]

[global.storage_provider.media_on_s3.s3]
bucket = "my-matrix-media"
region = "us-east-1"
key    = "AKIAIOSFODNN7EXAMPLE"
secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
```

Tuwunel now writes new media to S3 and reads from whichever provider holds
the file, trying the providers in name order (`media` before `media_on_s3`).

**Step 2**: Copy existing files to the new provider using the storage sync
admin command:

```
!admin query storage sync media media_on_s3
```

This copies all objects present in `media` but absent from `media_on_s3`.

**Step 3**: When the sync is complete and you have verified it, remove `"media"`
from both lists and restart or reload the configuration:

```toml
[global.media]
storage_providers  = ["media_on_s3"]
store_on_providers = []
```

## Importing media from a Conduit S3 bucket

This applies only if you are moving from Conduit (see
[Deployment](../deploying.md)) and Conduit kept its media in an S3 bucket
instead of on local disk. Tuwunel imports that media on first boot, the same way
it imports filesystem-backed Conduit media.

Add the settings below to your Tuwunel configuration file before the first boot.
They name Conduit's bucket as a second storage provider, the source. The example
imports into Tuwunel's own S3 bucket. A local destination works the same way, and
only the destination provider differs.

> [!IMPORTANT]
> List only your destination in `storage_providers`. If the source is listed too,
> the import also writes a second copy of every file into the Conduit bucket, and
> normal uploads keep going there afterward. The copies are harmless, because the
> key namespaces differ, but they waste space.

```toml
[global.media]
# Read and write normal media only on the destination, so the import does not
# also copy media back into the read-only source bucket.
storage_providers = ["media"]

[global.media.import.conduit]
# Name the provider the importer reads Conduit's originals from.
source_provider = "conduit_source"

# Match where Conduit stored its originals; look at one object key in the
# bucket before the first boot, leaving out the source's base_path (Conduit's
# media.path). A key that is the whole digest needs directory_depth = 0. A key
# under nested prefixes, such as ab/cd/<rest of the digest>, needs their count
# and length. Conduit's default, two prefixes of two characters, is shown.
directory_depth  = 2
directory_length = 2

# Destination: Tuwunel's own media store.
[global.storage_provider.media.s3]
endpoint = "https://s3.example.com"
bucket   = "tuwunel-media"
region   = "us-east-1"
key      = "AKIAIOSFODNN7EXAMPLE"
secret   = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"

# Source: Conduit's existing media bucket, read-only during the import.
[global.storage_provider.conduit_source.s3]
endpoint  = "https://s3.example.com"
bucket    = "conduit-media"
region    = "us-east-1"
key       = "AKIAIOSFODNN7EXAMPLE"
secret    = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"
base_path = "media"   # Conduit's media.path prefix; omit if it had none
```

Set these to match your Conduit server:

- `directory_depth` and `directory_length`: Tuwunel rebuilds each source object
  key from the file's content hash with these two values. Read them off one object
  key in the source bucket, as the comment in the example describes. Both default
  to 2, Conduit's default layout. Tuwunel refuses to start when `directory_depth`
  is above 0 and `directory_length` is 0, or when the two multiplied reach 64 or
  more.
- `base_path` on the source provider: if Conduit used a path prefix (its
  `media.path`), set it here.
- `use_vhost_request = false` on the source provider: set this if Conduit used
  path-style requests (`bucket_use_path = true`).

Then start Tuwunel. It copies each original file from the source bucket to the
destination and regenerates thumbnails on demand. The log line
`Imported Conduit media originals` means the import is done.

### If the import fails or finds nothing

If the source bucket is unreachable, Tuwunel tries each file twice, then stops
startup with an error message instead of dropping media. It does not mark the
import as done. Fix the bucket and restart, and the import runs again from the
beginning.

A genuinely missing object (a metadata entry whose file was already deleted) is
skipped and is not an error. If Tuwunel finds none of the files, it logs
`None of the Conduit media originals was found` and starts without them. This
usually means a wrong `base_path`, `directory_depth` or `directory_length`. The
import is not marked as done, so the next start asks the bucket for every object
again before it accepts connections. Correct the settings before you restart.

### After the import

The import copies and does not move. The source bucket is left untouched. Once
the migration completes and you have verified your media, remove the
`conduit_source` provider and the `[global.media.import.conduit]` section. You
can then delete the old objects from the source bucket whenever you like.

## Storage admin commands

These commands are available via `!admin query storage` and operate directly
on provider objects. They are useful for diagnostics, manual migrations, and
verifying provider state.

| Command | Description |
|---|---|
| `!admin query storage configs` | List all configured storage provider configurations. |
| `!admin query storage providers` | List all active storage provider instances. |
| `!admin query storage debug [<provider>]` | Print debug information for a provider. |
| `!admin query storage show [-p <provider>] <path>` | Show object metadata for a given path. |
| `!admin query storage list [-p <provider>] [<prefix>]` | List objects under an optional prefix. |
| `!admin query storage copy [-p <provider>] [-f] <src> <dst>` | Copy an object. `-f` overwrites an existing destination. |
| `!admin query storage move [-p <provider>] [-f] <src> <dst>` | Move (rename) an object. |
| `!admin query storage delete [-p <provider>] [-v] <path>…` | Delete one or more objects. `-v` prints each deletion. |
| `!admin query storage duplicates <src_provider> <dst_provider>` | List objects that exist in both providers. |
| `!admin query storage differences <src_provider> <dst_provider>` | List objects present in one provider but not the other. |
| `!admin query storage sync <src_provider> <dst_provider>` | Copy all objects from `src` that are missing in `dst`. |


## Startup checks

These options in the `[global.media]` section control what Tuwunel verifies
about stored media at startup. The scan reads only `<database_path>/media`,
where the implicit `media` provider keeps its files, whatever providers you
configure. The former top-level names `media_startup_check`,
`prune_missing_media` and `media_compat_file_link` are still accepted.

> [!WARNING]
> `prune_missing` deletes database records for good. Tuwunel deletes nothing at a
> start that finds none of the recorded files in `<database_path>/media`, as when
> the volume is not mounted. That protects one start only. A server left running
> without its volume stores new files in the empty directory, and the next start
> then deletes the metadata of everything else. If only some of the files are
> missing, their metadata is deleted for good.

| Option | Default | Description |
|---|---|---|
| `startup_check` | `true` | Scan `<database_path>/media` at startup. Removes database entries for files that no longer exist there (when `prune_missing` is enabled), and upgrades Conduit-era symlinks (when `compat_file_link` is enabled). Disable if startup is slow due to a large media directory and neither check applies to you. |
| `prune_missing` | `false` | During the startup scan, delete database metadata for any media file that is missing from `<database_path>/media`. Requires `startup_check = true`. It does nothing while media is read from anywhere else, such as an S3 or GCS bucket or a local provider with another `base_path`. Tuwunel logs a warning instead. |
| `compat_file_link` | `false` | Create Conduit-compatible symlinks alongside Tuwunel's media files. Only needed if you intend to switch back to Conduit. Requires `startup_check = true` to take effect. |
