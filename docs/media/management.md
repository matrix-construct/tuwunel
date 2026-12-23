# Media management

Tuwunel provides a set of admin room commands for inspecting and deleting
media. All commands are invoked in the admin room and prefixed with
`!admin media`.

## Inspecting media

### get-file-info

```
!admin media get-file-info <mxc_uri>
```

Returns the stored metadata for a media file: content type, file size,
creation time, and which user uploaded it. Useful for investigating a
reported file before deciding whether to delete it.

### get-remote-file

```
!admin media get-remote-file <mxc_uri> [-s <server>] [-t <timeout_ms>]
```

Fetches a remote media file from the originating server and returns its
metadata. The actual content is discarded after fetching so the admin room
is not flooded. Default timeout is 10 000 ms.

### get-remote-thumbnail

```
!admin media get-remote-thumbnail <mxc_uri> [-s <server>] [-t <timeout_ms>] [--width <px>] [--height <px>]
```

Like `get-remote-file` but requests a thumbnail at the given dimensions
(default 800×800). The reply shows the thumbnail's metadata and size in bytes.
It does not show the image.

## Deleting media

### Delete a single file

```
!admin media delete --mxc mxc://example.com/AbCdEfGhIjKl
```

Removes one media file from the database and from storage. Use
`get-file-info` first to confirm you have the right MXC URI.

### Delete media referenced by an event

When someone reports unwanted media in a message, replace
`$abc123:example.com` with the message's event ID and run this command in
the admin room.

```
!admin media delete-by-event --event-id $abc123:example.com
```

Tuwunel looks for media addresses (MXC URIs) in only three fields of the
event's `content`.

| Field | Media |
| --- | --- |
| `url` | Main file |
| `info.thumbnail_url` | Thumbnail |
| `file.url` | Encrypted file |

The reply counts successful deletions. If a deletion fails, Tuwunel logs a
warning and skips that file. To delete a missed file, run
`!admin media delete --mxc` followed by its MXC URI. Use the same command
for files listed elsewhere, such as an encrypted thumbnail in
`info.thumbnail_file.url`.

### Delete a list of MXC URIs

Paste a code block of MXC URIs into the admin room, one per line:

````
!admin media delete-list
```
mxc://example.com/AbCdEfGhIjKl
mxc://example.com/MnOpQrStUvWx
mxc://badserver.tld/YzAbCdEfGhIj
```
````

Errors on individual URIs are ignored. The command returns the total number
deleted and the number that failed to parse.

### Delete by time range

```
!admin media delete-range <duration> --older-than
!admin media delete-range <duration> --newer-than
```

Deletes remote media whose filesystem modification time falls outside the
given duration from now. Exactly one of `--older-than` or `--newer-than`
must be specified.

Duration format: `30s`, `5m`, `2h`, `7d`, etc.

By default only remote media is deleted. To also delete locally-uploaded
media, append the confirmation flag:

```
!admin media delete-range 90d --older-than --yes-i-want-to-delete-local-media
```

Examples:

```
# Delete all remote media older than 30 days
!admin media delete-range 30d --older-than

# Delete remote media uploaded in the last hour (e.g. after a spam burst)
!admin media delete-range 1h --newer-than
```

### Delete all media from a local user

```
!admin media delete-all-from-user <username>
```

Deletes every media file uploaded by the named local user. The username is
the localpart only, without the `@` or server name. Errors on individual
files are ignored.

### Delete all media from a remote server

```
!admin media delete-all-from-server <server_name>
```

Deletes every cached copy of remote media originating from the given server.
The reply reads `Deleted <count> total files.` The count is of media items. Each
item's thumbnails are deleted with it and are not counted separately.

If you enter your own server's name, the command refuses with
`This command only works for remote media by default.` To delete your local
media anyway, add the confirmation flag.

> [!WARNING]
> This deletes every media file your users have uploaded. You cannot undo it.

```
!admin media delete-all-from-server <your_server_name> --yes-i-want-to-delete-local-media
```

## Responding to a spam incident

The full incident playbook (cached-media delete, federation blocks, invite
gating, and the per-room policy-server option) lives in
[Policy and Moderation > Spam Incidents](../moderation/spam-incidents.md).
That page is the source of truth; refer to it when an incident is in
progress.
