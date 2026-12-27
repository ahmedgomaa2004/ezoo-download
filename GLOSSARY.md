# Ezoo Download

A multi-protocol desktop download manager and browser integration suite for segmented HTTP transfers, streaming media, torrents, and scheduled download queues.

## Language

### Downloads & Transfer Units

**Download**:
A single tracked transfer item in the manager, covering its source address, target file path, lifecycle state, and transfer progress.
_Avoid_: Job, entry, task, item

**Byte Segment**:
A contiguous byte range of a resumable HTTP **Download** transferred by one connection.
_Avoid_: Part, chunk, slice, connection range

**Media Fragment**:
An individual media slice (such as a `.ts` or `.m4s` resource) belonging to an HLS **Stream Variant**.
_Avoid_: Part, segment, chunk

**Stream Variant**:
One selectable quality or rendition (resolution, bitrate, codec, and optional audio track) advertised by a multi-variant media playlist.
_Avoid_: Format option, quality entry, track

**Partial File**:
The temporary on-disk file holding incomplete bytes for a **Download** prior to **Finalization**.
_Avoid_: Temp file, `.sgpart` file, staging part

**Probe**:
A pre-transfer inspection of a remote address to determine file size, filename, media type, validator headers, and byte-range support before creating **Byte Segments**.
_Avoid_: Preflight, metadata ping, head check

**Finalization**:
The post-transfer phase after 100% of bytes are received, encompassing integrity verification, media muxing or conversion, and atomic promotion of the **Partial File** to the final destination path.
_Avoid_: Post-processing, assembly, finishing, cleanup

### Organization & Scheduling

**Category**:
An automatic classification assigned to a **Download** based on its file type or user rules, determining its default destination folder.
_Avoid_: Tag, folder group, bucket

**Queue**:
An ordered, optionally scheduled list of **Downloads** with a concurrency limit; removing a completed **Download** from a **Queue** does not alter its **Category** or delete its file.
_Avoid_: Playlist, batch, schedule list

**Batch Group**:
A set of **Downloads** added together from a single bulk operation (such as a playlist, pattern expansion, or **Site Grabber** crawl) that share a combined completion notification.
_Avoid_: Queue, folder, collection

**Site Grabber**:
The crawler workflow that inspects a web page or link list to discover downloadable links for a **Batch Group**.
_Avoid_: Scraper, spider, link finder

### Browser Integration & Updates

**Native Host**:
The local native-messaging bridge executable that authenticates requests from the **Browser Extension** and launches the desktop application when closed.
_Avoid_: Helper, bridge app, daemon

**Browser Extension**:
The browser add-on that intercepts browser downloads, detects streaming media, and hands requests to the desktop application through the **Native Host** or local API.
_Avoid_: Add-in, plugin, connector

**Update Policy**:
The user-configured behavior governing application updates (`Manual`, `Notify`, or `Auto`), independent of upstream releases.
_Avoid_: Auto-update flag, update mode
