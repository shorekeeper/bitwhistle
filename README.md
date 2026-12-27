<p align="center">
  <img src="assets/banner.svg" alt="Bitwhistle" width="860">
</p>

<h1 align="center">Bitwhistle</h1>

<p align="center">
  <strong>Windows x64</strong> | <strong>Rust 1.77+</strong> | <strong>Vulkan or OpenGL 2.1</strong> | <strong>WASAPI or WinMM</strong> | <strong>Dependencies 0</strong> | <strong>Version 0.1.0</strong>
</p>

Bitwhistle is a native Windows application that carries data over an audio channel: a speaker and a microphone, or the audio path of a radio. It sends text and commands with acknowledgments, runs addressed conversations between terminals, and transmits images line by line.

The application has five parts. Two MFSK modems turn bytes into tones: a six-voice Acoustic modem and a three-voice Radio modem. Two transports sit on top of them: packet fragmentation and selective block retransmission. Dialogue adds terminal addressing, message history and a chat interface over Radio. Scan is an independent image format with analog pixel tones and protected metadata. Signal and Link show what the audio channel and the half-duplex controllers are doing.

The interface, font parser, glyph rasterizer, audio owners, protocol codecs, finite-field arithmetic, signal processing and SPIR-V assembly are written in Rust. Native integration uses handwritten Win32, WinMM, WASAPI/COM, WIC, Vulkan and WGL/OpenGL declarations. The Cargo manifest has an empty `[dependencies]` table. The license is 0BSD.

<p align="center"><img src="assets/workspace.png" alt="Workspace: encoder, decoder and waveform" width="860"></p>

## Features

- **Text and commands:** UTF-8 documents, acknowledged packet fragmentation, selective retransmission, live reception, local waveform generation and inspection, WAV export.
- **Physical codecs:** `6x16-MFSK` Acoustic and `3x16-MFSK` Radio, each with Robust, Normal and Fast profiles and RS(32,24) protection.
- **Dialogue:** addressed and broadcast Radio messages with terminal IDs and callsigns, compressed envelopes, per-window ACK, missing-window recovery, a sixteen-entry outbox, per-channel drafts, contacts, searchable history, slash commands and mentions.
- **Scan:** monochrome or YCbCr 4:1:1 images up to 256 pixels per side, progressive publication, selectable address redundancy, 6 or 8 ms group-header timing, 0.5 to 8 ms pixel intervals, P2P parameter exchange or multipoint broadcast, repeats and one to four sequence passes.
- **Scan tools:** source editor with crop, rotation, reflection, tone and four caption layers; a session collection of 128 rasters; observation maps for missing planes and signal quality; BMP export.
- **Signal:** live spectrum and waterfall from a 2048-point FFT on CPU or Vulkan compute, twenty seconds of retained PCM, decoder event markers, WAV export and offline replay through the physical decoders.
- **Link:** a timeline of audio, transfer and Scan controller stages with deadlines and progress counters.
- **Audio:** WASAPI Shared, WASAPI Exclusive or WinMM; independent capture and playback gain; native and scaled input meters; discontinuity counters; configurable VOX lead-in.
- **Interface:** application-rendered window chrome, per-monitor DPI scaling, keyboard traversal, numeric entry, English and Russian catalogues, retained INI settings, session log.
- **Rendering:** Vulkan, with an OpenGL 2.1 renderer used automatically when Vulkan cannot start or selected in settings.

Scan uses private Bitwhistle framing and is incompatible with VIS, Martin, Scottie and MMSSTV. Radio keying, PTT, RF channel selection and carrier sensing belong to external equipment and the operator. Encryption and authentication are unavailable.

## Requirements and launch

The configured target is `x86_64-pc-windows-msvc`. Linkage uses `rust-lld` from the Rust toolchain and `raw-dylib` imports for system DLLs.

| Component | Use |
|---|---|
| 64-bit Windows | Window, audio, clipboard, dialogs, WIC |
| Rust 1.77 or later with the target libraries | Compilation and linkage |
| Vulkan driver, or an OpenGL 2.1 driver | Interface rendering; Vulkan also provides the optional spectrum compute path |
| Audio endpoints | Capture and playback |
| PowerShell 7.3+ | Project helper scripts |

Build with `cargo build --release`; the executable is `target/release/bitwhistle.exe`. Run tests with `cargo test`.

`build.rs` embeds a version record and the icon `assets/bitwhistle.ico` into the executable. The environment variable `BITWHISTLE_ICON` selects another icon file. Without an icon file the build prints a warning and the executable uses the system default icon.

The directory `lang` with `en_US.lang` and `ru_RU.lang` must sit beside the executable or in the working directory. Both files are required at startup.

A startup failure opens an error window with the message and a Copy button. Enter or Escape closes it.

| Invocation | Configuration |
|---|---|
| `bitwhistle.exe` | `bitwhistle.ini` |
| `bitwhistle.exe --profile a` | `bitwhistle-a.ini` |
| `bitwhistle.exe --profile rx_one` | `bitwhistle-rx_one.ini` |

Configuration files reside beside the executable. Profile names contain one to thirty-two ASCII letters, digits, hyphens or underscores, begin with a letter or digit and are normalized to lowercase. The window title shows the profile and the process identifier. Two instances on one machine should use different profiles; each profile has its own settings, message history and terminal identity.

## Workspaces

| Tab | Contents |
|---|---|
| **Workspace** | Encoder on the left, decoder on the right, waveform plot below |
| **Settings** | Side menu with Interface, Audio and Display pages |
| **Journal** | Receive diagnostics and the application log |
| **Scan** | Image preparation, transmission, reception, editor, collection |
| **Signal** | Spectrum, waterfall, PCM history, replay |
| **Link** | Controller stages, timeline, transition list |
| **Dialogue** | Conversations, history, composer |

The Workspace encoder has three pages. **Transfer** sends the complete document with acknowledgments. **Buffer tools** generates one packet or one selective window, plays it, inspects it locally and exports WAV. **VOX** configures the modem lead-in. The decoder panel starts live reception and shows received text; the option to use terminal identity routes Workspace text through the Dialogue transport.

Generated PCM keeps the choices captured during generation. Active audio operations and managed exchanges keep their start-time device and protocol settings.

### Interface controls

- **Sliders:** drag, mouse wheel, arrow keys; double-click the number to type a value.
- **Shift / Ctrl / Shift + Ctrl:** fine, coarse and extra-fine pointer adjustment.
- **Page Up / Page Down:** ten displayed steps.
- **Tab / Shift + Tab:** keyboard traversal.
- **Enter / Space:** activate the focused control. **Escape:** cancel entry or close a list.

Documents support selection, copy, cut, paste, Undo, Redo, word and page navigation, and optional word wrap. The internal line separator is LF; the clipboard uses CRLF. In the Dialogue composer Enter sends and Shift + Enter inserts a newline.

<p align="center"><img src="assets/settings.png" alt="Settings: interface page" width="860"></p>

## Audio

All physical paths use mono signed 16-bit PCM at **48000 samples per second**. Capture reaches the application in blocks of 2048 samples:

$$
T_{\mathrm{block}}=\frac{2048}{48000}=42.666\ldots\ \mathrm{ms}.
$$

| Backend | Behavior |
|---|---|
| WASAPI Shared (default) | Windows mixes and converts to the endpoint format |
| WASAPI Exclusive | Requires an endpoint format at 48000 Hz; PCM 16/24/32 or float32, one to eight channels |
| WinMM | waveIn/waveOut with eight stable native buffers |

A backend that fails to open reports an error; the application keeps the selected backend. All native handles live on one audio owner thread. Changing the backend resets both endpoint selections to the default.

WASAPI selections are stored by endpoint ID. WinMM selections are stored by index and name; a unique name recovers a changed index. A missing or ambiguous device produces an error. The default entry follows the Windows default device at open time.

Capture gain admits -24 to +24 dB, playback gain -60 to 0 dB. Scaling rounds and clamps to the 16-bit rails. For samples $s_j$ with $x_j=s_j/32768$:

$$
L_{\mathrm{RMS}}=20\log_{10}\max\left[10^{-6},\sqrt{\tfrac{1}{N}\sum x_j^2}\right],\qquad
L_{\mathrm{peak}}=20\log_{10}\max\left[10^{-6},\max_j|x_j|\right].
$$

The display floor is -120 dBFS. Rail counts identify samples at `-32768` or `32767`. Input readouts show native PCM and application-scaled PCM separately. Device volume, Windows enhancements and hardware AGC stay under system control.

Each captured block carries a session identifier and a sequence number. A reusable pool holds thirty-two blocks (128 KiB). A full queue or an empty pool drops the application block while native capture continues; the next sequence number exposes the gap. The ordinary receiver resets physical synchronization after a gap. Accepted transport blocks, Dialogue assemblies and Scan pixels survive it.

Output completion comes from the native backend: WOM_DONE for WinMM, drained padding for WASAPI.

## VOX lead-in

| Signal | Parameters |
|---|---|
| Single tone | First frequency |
| Two tones | First and second frequency |
| Frequency sweep | Start and end frequency |
| Balanced wake comb | Carrier grid of the physical mode |
| Answer tone | 2100 Hz with a phase reversal every 450 ms |
| ANSam | Answer tone with 15 Hz amplitude modulation at 20 percent depth |
| FSK training | 300 baud FSK between 1300 and 1700 Hz keyed by a seven-bit LFSR |
| Packet flags | 1200 baud tones at 1200 and 2200 Hz carrying NRZI `0x7E` flags |
| Chirp train | Sweep from the first to the second frequency, repeated every 100 ms |

Duration admits 1 to 5000 ms, frequencies 300 to 2700 Hz, peak -60 to -3 dBFS, edge fade 0 to 100 ms. An optional balanced comb with its own duration can follow the wake signal.

The lead-in is inserted after the 60 ms leading guard of a modem buffer and before its start comb. Payload PCM keeps its order. With **Follow output attenuation** the playback gain is added to the lead-in peak.

Data playback follows the master switch. ACK/Repeat playback and buffer previews have their own switches. **Test warm-up** plays the signal at any master setting. Scan groups carry their own wake tone; Scan P2P control records use the Radio lead-in.

The lead-in is audio only. Enabling VOX on the radio and releasing PTT belong to the radio.

## Physical modems

Each voice group transmits one of sixteen tones, carrying four bits:

$$
f_{g,v}=f_{\mathrm{base}}+\Delta f(16g+v),\qquad v\in\{0,\ldots,15\}.
$$

| Path | Voices | Tone centres | Spacing | Bits per frame |
|---|---:|---:|---:|---:|
| Acoustic `6x16-MFSK` | 6 | 1406.250 to 5859.375 Hz | 46.875 Hz | 24 |
| Radio `3x16-MFSK` | 3 | 468.750 to 2671.875 Hz | 46.875 Hz | 12 |

| Profile | Frame samples | Frame duration | Transition samples | Analysis samples |
|---|---:|---:|---:|---:|
| Robust | 3072 | 64 ms | 384 | 2048 |
| Normal | 2048 | 42.667 ms | 256 | 1024 |
| Fast | 1536 | 32 ms | 192 | 1024 |

Transitions use raised-cosine mixing. The receiver detects the profile from the start markers.

| Profile | Acoustic raw bit/s | Radio raw bit/s |
|---|---:|---:|
| Robust | 375 | 187.5 |
| Normal | 562.5 | 281.25 |
| Fast | 750 | 375 |

Delivered rate is lower: parity, transport records, acquisition, turnaround, acknowledgments and retransmissions all take time.

A burst contains a 60 ms guard, a 16384-sample start comb (341.3 ms), four profile-marker frames, data, two ending-marker frames, a transition tail, a 16384-sample ending comb and a 60 ms guard. Bytes are whitened by position before nibble packing.

For $B$ codewords and frame size $N_f$:

$$
N_{\mathrm{PCM}}=2N_{\mathrm{guard}}+2N_{\mathrm{comb}}+(4+N_{\mathrm{data}}+2)N_f+N_{\mathrm{fade}},
\qquad
N_{\mathrm{data}}=\begin{cases}\lceil 32B/3\rceil,&\text{Acoustic}\\ \lceil 64B/3\rceil,&\text{Radio}\end{cases}
$$

A full Radio window of nine codewords lasts 9.256 s at Normal, before VOX and turnaround.

Radio reception searches candidate origins once each. The start comb is screened under additive carrier offsets in 23.4 Hz steps and the offset is refined in 3 Hz steps, which covers a tuning error of about +/-60 Hz. Exact-grid windows use one FFT; acquired frequency offsets use Goertzel banks. The start comb trains a per-carrier power correction for the first two voice groups, limited to +/-12 dB. A verified new start supersedes an unfinished burst.

## Error correction and integrity

The shared code has twenty-four data bytes and eight parity bytes over $\mathrm{GF}(256)$ with polynomial `0x11D`. Position $i$ uses the point $X_i=2^{i+1}$:

$$
S_j=\sum_{i=0}^{31}c_iX_i^j=0,\qquad j=0,\ldots,7.
$$

Radio records, Acoustic selective records and Scan group headers use syndrome processing, Berlekamp-Massey, a root search and a bounded Vandermonde solve, with the budget

$$
2E+S\leq 8
$$

for $E$ unknown errors and $S$ erasures. Erasure candidates are bytes with confidence below 0.40. Every corrected candidate must also pass the record CRC. Acoustic packet blocks carry no check of their own and use a search over low-confidence positions: one or two bytes anywhere, three or four within the suspect set.

Byte confidence is the weaker of its two nibble separations:

$$
q=\frac{P_{\mathrm{best}}-P_{\mathrm{second}}}{P_{\mathrm{best}}+P_{\mathrm{second}}+1}.
$$

CRC-16 uses polynomial `0x1021`, initial value `0xFFFF`, MSB first; the check value of `123456789` is `0x29B1`. Dialogue envelopes and local files use CRC-32.

## Text and command transport

### Packet

| Field | Size | Representation |
|---|---:|---|
| Preamble | 16 bytes | Repeated `0x55` |
| Synchronization | 4 bytes | `1A CF FC 1D` |
| Version | 1 byte | 1 |
| Kind | 1 byte | Text, Command, ACK, Repeat |
| Flags | 1 byte | ACK requested in bit 0 |
| Header length | 1 byte | 8 |
| Sequence | 2 bytes | Big-endian |
| Payload length | 2 bytes | Big-endian |
| Payload | 0 to 1024 bytes | Kind-specific |
| CRC-16 | 2 bytes | Big-endian |

Packet transport uses Acoustic. A message is split into 192-byte fragments with a twelve-byte envelope holding message identity, index and count. The maximum message is 16384 bytes (eighty-six fragments). An accepted ACK advances to the next fragment; a retry keeps the same sequence.

### Selective

Selective transport works on Acoustic and Radio. Each record is one RS codeword of twenty-four bytes including CRC-16.

| Record | Contents |
|---|---|
| Header | Session, window base, span, sent mask, message size and identity, kind, profile |
| Data | Session, block sequence, length, up to fifteen payload bytes |
| ACK | Session, window base, span, received mask, completion flag |
| Repeat | Request to resend |

A window has up to eight data blocks (120 bytes). The ACK bitmap names accepted blocks and the next burst carries the missing ones. The maximum message is 16384 bytes. The receiver shows the contiguous confirmed prefix.

### Commands

| Command | Reply |
|---|---|
| `ping` | `pong` |
| `status` | Ready state, profiles, FEC name |
| `help` | Command list |
| `echo TEXT` | The text |

Replies are limited to ninety-six bytes and travel in the packet ACK. The selective path displays command text.

## Acknowledged exchanges

An exchange copies physical mode, transport, profile, endpoints, gain, VOX routing and retry policy at start.

1. Prepare the waveform on the modulation worker.
2. Close capture and wait for native completion.
3. Wait for the guard.
4. Play and wait for native output completion.
5. Reopen capture and start a fresh decoder.
6. Start the ACK deadline.
7. Apply a matching ACK or retry the current burst.

Selective bursts keep a minimum 650 ms tail guard.

| Setting | Range | Default |
|---|---:|---:|
| ACK timeout | 8000 to 60000 ms | 10000 ms |
| Turnaround | 650 to 5000 ms | 700 ms |
| Next burst | 0 to 5000 ms | 250 ms |
| Retry limit | 1 to 12 | 3 |
| Automatic replies | On/off | On |

Newly confirmed bytes reset the attempt counter. At the limit the session pauses for manual Retry or Cancel. Completion and cancellation restore the previous capture and decoder state.

## Dialogue

Dialogue runs addressed conversations over Radio. Each terminal has a nonzero 32-bit ID, generated on first start, and an optional callsign of up to sixteen ASCII letters, digits, slashes or hyphens. Destination zero is broadcast.

### Records

Each burst has one routing header and up to eight data records. All are twenty-four-byte RS data records with CRC-16; integers are little-endian.

| Record | Tag | Contents |
|---|---|---|
| Header | `0xB7` | Following count, source, destination, message ID, reply ID, base sequence, span, kind and final-window flag |
| Data | `0xB9` | Source, message ID, sequence, length, up to nine payload bytes |
| ACK | `0xBA` | Source, destination, message ID, base, span, received bitmap |
| Request | `0xBB` | Same layout; the bitmap names missing records |

A full window carries 72 wire bytes. At Radio Normal it lasts 9.256 s.

### Envelope

A message travels as an `ANI1` envelope: total length, compression flag, expanded length, CRC-32, then routing identity, callsigns and payload. The body is compressed with a bounded LZ scheme (4096-byte distance, matches of 3 to 18 bytes) when that makes it shorter. The payload limit is 16000 bytes and the wire limit 16384 bytes. The CRC-32 binds route and content; a message enters history after it passes.

### Delivery

- **Direct messages:** the receiver ACKs each window with a bitmap. The sender resends missing records. Progress resets the attempt counter; at the limit the message pauses and can be continued.
- **Broadcast:** receivers stay silent. The sender advances after each window finishes playing.
- **Recovery:** the operator can request missing windows of an incomplete incoming message. The original sender answers from its retained copy. One request covers the whole message; bounded attempts apply.
- **Partial text:** the contiguous received prefix is shown while the message arrives.
- **Outbox:** up to sixteen messages wait in order. A message departs after its file is saved, capture is ready and the channel has been quiet for 650 ms.

Message states are Queued, Preparing, Sending, Confirmed, Broadcast, Receiving, Received, Interrupted and Failed.

### Interface

The left panel holds identity, contacts, channel selection, decoder readouts and actions for the selected message. The right side holds the transcript, an optional complete-message pane and the composer.

| Command | Action |
|---|---|
| `/to CALLSIGN\|ID TEXT` | Send one message to a terminal |
| `/chat CALLSIGN\|ID` | Open a direct channel |
| `/all` | Open the broadcast channel |
| `/reply [#local] TEXT` | Reply to a received message |
| `/retry` | Retry storage or continue a paused message |
| `/recover` | Request missing windows |
| `/cancel` | Remove or stop the selected message |
| `/find TEXT` | Search saved text in the channel |
| `/help [command]` | Show command help |

<p align="center"><img src="assets/dialogue.png" alt="Dialogue: transcript, command completion and composer" width="860"></p>

Two leading slashes send a literal slash. Typing a command or `@` opens completion with up to eight ranked choices. Mentions of known terminals are colored and show a tooltip with ID and presence. A terminal counts as online for a configurable 30 to 3600 seconds (default 180) after its last admitted record.

Each channel keeps its own draft. Display options cover sender colors, delivery state, byte progress, identifiers, reply captions and UTC timestamps.

### Storage

Dialogue data lives in a directory named after the configuration file with the extension `.messages`.

| File | Contents | Bound |
|---|---|---|
| `XXXXXXXXXXXXXXXX.bwm` | One complete message, state and first-observation time | 20 KiB each |
| `drafts.bwd` | Channel drafts | 64 drafts |
| `contacts.bwc` | ID, callsign, local label | 128 contacts |
| `exchanges.bwx` | Incomplete receive assemblies and outgoing window progress | 8 and 16 entries |

Every file carries a checksum and is replaced through a temporary sibling. The visible working set holds 128 messages; older ones stay on disk and load in pages of thirty-two. After a restart, unfinished outgoing messages can resume from their acknowledged window and incomplete incoming ones can be recovered.

## Scan image representation

<p align="center"><img src="assets/scan.png" alt="Scan: prepared source and progressive reception" width="860"></p>

Sources and edited canvases are at most 256 pixels per side. Preparation reduces the longest side to the selected bound.

| Mode | Values per row |
|---|---:|
| Mono | $W$ luma |
| Colour YCbCr 4:1:1 | $W$ luma, $\lceil W/4\rceil$ Cb, $\lceil W/4\rceil$ Cr |

Chroma keeps full vertical resolution and averages groups of four pixels horizontally.

$$
Y=\frac{77R+150G+29B+128}{256},\quad
Cb=128+\left\lfloor\frac{-43R-85G+128B+128}{256}\right\rfloor,\quad
Cr=128+\left\lfloor\frac{128R-107G-21B+128}{256}\right\rfloor
$$

$$
R=Y+1.402(Cr-128),\quad
G=Y-0.344136(Cb-128)-0.714136(Cr-128),\quad
B=Y+1.772(Cb-128)
$$

Each plane value $p\in[0,255]$ selects one tone:

$$
f(p)=1500+\frac{800p}{255}\ \mathrm{Hz}.
$$

The oscillator keeps continuous phase through the whole group.

| Pixel interval | Samples | Status |
|---|---:|---|
| 0.50 ms | 24 | Experimental |
| 0.75 ms | 36 | Experimental |
| 1 to 8 ms in 1 ms steps | 48 to 384 | Standard |

Shorter intervals give the frequency estimator fewer samples.

Every component starts with a 24 ms calibration sequence:

| Segment | Frequency | Duration |
|---|---:|---:|
| Synchronization | 1050 Hz | 8 ms |
| Black reference | 1500 Hz | 6 ms |
| White reference | 2300 Hz | 6 ms |
| Separator | 1900 Hz | 4 ms |

The receiver measures both references within +/-40 Hz in 5 Hz steps and scales pixels between them. Marker timing uses a twelve-sample coarse search and single-sample refinement.

## Scan groups and addresses

Every group describes itself, so a receiver can start at any group.

| Offset | Contents |
|---|---|
| `0..4` | `BWS5` |
| `4..12` | Content identifier |
| `12..14` | Width |
| `14..16` | Height |
| `16..18` | First row |
| `18` | Row count |
| `19` bits `0..1` | Mode |
| `19` bits `2..6` | Address and timing flags |
| `20..22` | Pixel interval, microseconds |
| `22..24` | CRC-16 |

The record is sent as an RS(32,24) codeword. Tones are `625 + 125*n` Hz. Eight acquisition symbols last 8 ms each; sixty-four data symbols last 6 or 8 ms.

| Header speed | Acquisition | Metadata | Total |
|---|---:|---:|---:|
| Normal | 64 ms | 512 ms | 576 ms |
| Fast | 64 ms | 384 ms | 448 ms |

Normal acquisition values are `[0,15,2,13,5,10,7,8]`; Fast uses their complements. The receiver also accepts BWS1 to BWS4.

An address holds row, component code and CRC-16.

| Protection | Check bytes | Unknown errors | Erasures | At 8 ms | At 6 ms |
|---|---:|---:|---:|---:|---:|
| CRC only | 0 | 0 | 0 | 64 ms | 48 ms |
| RS(6,4) | 2 | 1 | 2 | 96 ms | 72 ms |
| RS(8,4) | 4 | 2 | 4 | 128 ms | 96 ms |
| RS(12,4) | 8 | 4 | 8 | 192 ms | 144 ms |

The address CRC covers the group metadata, so an address from another group fails. **Component addressing** puts an address before Y, Cb and Cr. **Y-only addressing** puts one before Y; after a lost marker the receiver waits for the next Y.

The content identifier is an FNV-1a hash of dimensions, pixel interval and plane values. Grouping, wake, address settings, header speed, topology and passes leave it unchanged, so repeats fill the same picture.

## Scan reception

Header search runs alongside pixel decoding. Published pixels belong to pictures held by the interface and survive decoder resets, capture gaps and reopened input.

After a lost calibration marker, addressed groups resume at a later component whose address decodes; unaddressed groups wait for the next header.

Each pixel window is fitted with a sinusoid at thirty-three frequencies between the measured references:

$$
E_f=\mathbf{s}^{T}A(A^{T}A)^{-1}A^{T}\mathbf{s},\qquad A_{j,0}=\cos\omega j,\ A_{j,1}=\sin\omega j.
$$

The best bin gets parabolic refinement. A pixel is admitted when the fit explains at least 55 percent of the window energy. Its quality is

$$
q_{\mathrm{pixel}}=\min(q_{\mathrm{fit}},q_{\mathrm{reference}},q_{\mathrm{marker}})\left(1-\frac{N_{\mathrm{rail}}}{N}\right).
$$

Each Y, Cb and Cr sample keeps its highest-quality observation across repeats. Pixel values have analog accuracy; FEC covers headers and addresses.

Missing luma shows as a checker pattern. Luma without chroma shows as gray. Four pictures are retained; a fifth replaces the oldest.

### Observation maps

The received preview can show the image, missing luma, missing colour or signal quality. Maps leave the stored picture unchanged, and BMP export always writes the image. Dragging over the preview selects rows and shows statistics for them. If the same image is prepared locally, **Repeat selected rows** retransmits the groups that cover the selection.

<p align="center"><img src="assets/scan-map.png" alt="Scan observation map with selected rows" width="860"></p>

## Scan P2P and MP

**P2P** sends a Radio Offer before the image and waits for a matching ACK. The Offer carries a token, the picture identifier, dimensions, mode, pixel interval, address and header settings, rows per group, pause and pass count. The ACK echoes all of it. It confirms that the receiver accepts the parameters; pixel delivery is judged from the received picture. The Offer is retried up to the retry limit. P2P assumes one replying receiver.

**MP** sends groups directly. Receivers stay silent and can join at any group.

- **Continue current group:** resume an interrupted route.
- **Repeat selected groups:** send a group range once.
- **Sequence passes:** send the whole image one to four times.
- **Stop scan activity:** stop and restore the previous audio state.

## Scan timing

With width $W$, $C$ components (1 or 3), $A$ addressed components per row, pixel time $T_p$, address symbol $T_a$, header symbol $T_h$ and $r$ check bytes:

$$
V=\begin{cases}W,&\text{Mono}\\ W+2\lceil W/4\rceil,&\text{Colour}\end{cases}
\qquad
T_{\mathrm{row}}=VT_p+24C+2(4+r)T_aA
$$

$$
T_{\mathrm{group}}=60+T_{\mathrm{wake}}+64+64T_h+RT_{\mathrm{row}}+8+60\ \ \mathrm{ms}
$$

Preparation fits as many rows per group as the burst limit allows, up to the requested count and sixty-four.

Example rows for Colour width 64 (96 values):

| Pixel | Address | Row total |
|---|---|---:|
| 2 ms | RS(12,4), 8 ms, each component | 840 ms |
| 2 ms | RS(6,4), 8 ms, each component | 552 ms |
| 2 ms | RS(6,4), 6 ms, Y only | 336 ms |
| 1 ms | RS(6,4), 6 ms, Y only | 240 ms |
| 0.5 ms | RS(6,4), 6 ms, Y only | 192 ms |

Burst limit admits 2 to 60 s, wake 0 to 5000 ms, pause 0 to 5000 ms, level -30 to -3 dBFS. A radio time-out timer should exceed one group with margin.

## Scan presets

A preset changes the next preparation. Topology, level, endpoints, gain and VOX keep their values. Address notation is code / symbol ms / placement.

### Standard

| Preset | Side | Pixel ms | Header ms | Address | Rows | Burst s | Pause ms | Wake ms |
|---|---:|---:|---:|---|---:|---:|---:|---:|
| B&W 32 Quick | 32 | 1 | 6 | RS(6,4) / 6 / Y | 32 | 10 | 100 | 100 |
| B&W 64 Quick | 64 | 1 | 6 | RS(6,4) / 6 / Y | 64 | 15 | 100 | 100 |
| B&W 64 Progressive | 64 | 2 | 8 | RS(6,4) / 8 / Each | 8 | 5 | 250 | 200 |
| B&W 96 Balanced | 96 | 2 | 8 | RS(6,4) / 8 / Y | 32 | 15 | 250 | 200 |
| B&W 128 Balanced | 128 | 2 | 6 | RS(6,4) / 6 / Y | 32 | 15 | 100 | 200 |
| B&W 192 Large | 192 | 2 | 6 | RS(6,4) / 6 / Y | 64 | 20 | 100 | 200 |
| B&W 256 Large | 256 | 2 | 6 | RS(6,4) / 6 / Y | 64 | 20 | 100 | 200 |
| B&W 128 Fine | 128 | 4 | 8 | RS(8,4) / 8 / Each | 16 | 15 | 250 | 300 |
| B&W 64 Experimental 0.75 | 64 | 0.75 | 6 | RS(6,4) / 6 / Y | 64 | 10 | 100 | 100 |
| B&W 64 Experimental 0.50 | 64 | 0.50 | 6 | RS(6,4) / 6 / Y | 64 | 10 | 100 | 100 |
| Colour 32 Quick | 32 | 1 | 6 | RS(6,4) / 6 / Y | 32 | 10 | 100 | 100 |
| Colour 64 Quick | 64 | 1 | 6 | RS(6,4) / 6 / Y | 32 | 15 | 100 | 100 |
| Colour 64 Progressive | 64 | 2 | 8 | RS(6,4) / 8 / Each | 4 | 5 | 250 | 200 |
| Colour 96 Balanced | 96 | 2 | 8 | RS(6,4) / 8 / Each | 16 | 15 | 250 | 200 |
| Colour 128 Balanced | 128 | 2 | 6 | RS(6,4) / 6 / Y | 32 | 15 | 100 | 200 |
| Colour 192 Large | 192 | 2 | 6 | RS(6,4) / 6 / Y | 32 | 20 | 100 | 200 |
| Colour 256 Large | 256 | 2 | 6 | RS(6,4) / 6 / Y | 32 | 20 | 100 | 200 |
| Colour 128 Fine | 128 | 4 | 8 | RS(8,4) / 8 / Each | 8 | 15 | 250 | 300 |
| Colour 64 Experimental 0.75 | 64 | 0.75 | 6 | RS(6,4) / 6 / Y | 32 | 10 | 100 | 100 |
| Colour 64 Experimental 0.50 | 64 | 0.50 | 6 | RS(6,4) / 6 / Y | 32 | 10 | 100 | 100 |

### Resilience

All use 8 ms headers and RS(12,4) addresses at 8 ms before each component.

| Preset | Side | Pixel ms | Rows | Burst s | Pause ms | Wake ms | Passes |
|---|---:|---:|---:|---:|---:|---:|---:|
| B&W 64 Protected | 64 | 2 | 8 | 10 | 500 | 400 | 1 |
| B&W 64 Two passes | 64 | 2 | 8 | 10 | 500 | 400 | 2 |
| B&W 128 Short groups | 128 | 3 | 4 | 10 | 500 | 500 | 2 |
| B&W 128 Long pixels | 128 | 6 | 4 | 15 | 750 | 500 | 2 |
| Colour 64 Protected | 64 | 2 | 4 | 10 | 500 | 400 | 1 |
| Colour 64 Two passes | 64 | 2 | 4 | 10 | 500 | 400 | 2 |
| Colour 128 Short groups | 128 | 3 | 2 | 10 | 500 | 500 | 2 |
| Colour 128 Long pixels | 128 | 6 | 2 | 15 | 750 | 500 | 2 |

## Scan source editor

The recipe runs in this order: crop in source pixels, clockwise quarter-turn rotation, horizontal and vertical reflection, brightness and contrast, optional grayscale, captions.

$$
c'=\operatorname{clamp}_{[0,255]}\left[(c-127.5)\left(1+\frac{K}{100}\right)+127.5+B\right]
$$

Brightness $B$ admits -96 to 96, contrast $K$ -75 to 100 percent.

Up to four single-line captions of at most 256 UTF-8 bytes are allowed, sized 6 to 64 image pixels, positioned by centre in percent, in White, Yellow, Red, Cyan or Black, with optional dark backing and black outline. Text is kept inside the canvas and shrunk when too wide.

Crop and text can be set by dragging on the canvas. Undo and Redo hold thirty-two recipes each. One caption layout can be remembered for the session and applied to another source. Rendering runs on the Scan worker; a finished composition becomes the transmission source and can be saved as BMP.

<p align="center"><img src="assets/scan-editor.png" alt="Scan source editor with crop and caption" width="860"></p>

## Image collection

The collection holds opened sources and finished edits for the current session.

| Property | Behavior |
|---|---|
| Capacity | 128 images, 256 pixels per side |
| Duplicates | Identical rasters share one entry |
| Full collection | Rejects a new image; existing entries stay |
| Removal | Explicit deletion or application exit |
| Export | Selected image as BMP |

**Use image** makes the selected raster the new editor source.

## Signal

Signal observes the capture path while reception continues unchanged.

- **Spectrum:** 2048-point Hann FFT, 23.4375 Hz per bin, 0 to 6000 Hz, levels in peak dBFS.
- **Rate:** 1 to 120 observations per second, default 60, scheduled by sample count.
- **Backend:** Vulkan compute in batches of up to eight windows, or CPU. A GPU failure switches to CPU and reports the reason. Under the OpenGL renderer the spectrum is computed on the CPU.
- **Waterfall:** 256 rows, scrolled by a capture clock delayed two blocks.
- **History:** the latest twenty seconds of contiguous PCM. A gap or a new capture session clears it.
- **Markers:** header, accepted, ACK, loss and gap events at the sample where the decoder reported them.
- **Freeze, export:** freeze stops admission; the history exports as WAV.
- **Replay:** runs the frozen PCM through the Scan, Radio, Packet or Acoustic block decoder and shows counts and, for Scan, the decoded picture. Replay results stay in this view.

<p align="center"><img src="assets/signal.png" alt="Signal: waterfall, decoder markers and spectrum" width="860"></p>

## Link

Link shows three lanes: native audio, acknowledged transfer and Scan. Each lane shows its stage, detail text, counters, progress and the time left to a deadline. The timeline spans 15 to 300 seconds and the list keeps the last ninety-six transitions. States are sampled ten times per second, so a stage shorter than that can be missed. Stop buttons for a running transfer or Scan are available here.

<p align="center"><img src="assets/link.png" alt="Link: controller timeline during an acknowledged exchange" width="860"></p>

## Journal

| Source | Contents | Bound |
|---|---|---|
| Receive | Packets, blocks, corrections, confidence, frequency offset, timing drift, Radio header diagnostics | 96 lines of 512 bytes |
| Application | Recent log records from all subsystems | 128 lines |

Each run writes a log file beside the configuration: `<config>-<pid>-<unix ms>.log`, limited to 8 MiB. Existing logs are kept.

## Rendering and fonts

The interface and image textures are rendered by Vulkan or by OpenGL 2.1. The `[render] backend` setting selects the renderer at launch; a changed value applies at the next launch.

| Backend | Behavior |
|---|---|
| `auto` (default) | Vulkan; OpenGL when Vulkan cannot be initialised. The reason appears in Settings and in the log |
| `vulkan` | Vulkan only; a failure is a startup error |
| `opengl` | OpenGL 2.1 only |

Signal processing and image composition run on CPU workers; Vulkan adds the optional spectrum compute path. With Vulkan each frame slot owns its command pool, fence and mapped buffers. With OpenGL the presentation choice maps to the swap interval: FIFO modes wait for the vertical blank, Mailbox and Immediate do not. Drawing order is base interface, application data, popups and the window border.

| Presentation | Selection |
|---|---|
| Auto with VSync | FIFO |
| Auto without VSync | Mailbox, then Immediate, then FIFO |
| FIFO, FIFO relaxed, Mailbox, Immediate | Explicit request with fallback |

The frame limit is separate; zero disables it.

TrueType outlines are parsed and rasterized into a fixed glyph atlas. Fonts are searched in the configured path, a `fonts` directory beside the executable, then Windows Fonts. Character maps 0, 4, 6 and 12 are supported; a TTC uses its first face. CFF outlines, shaping, hinting and GPOS/GSUB are unsupported.

## Configuration and storage

The INI file is read at startup and written on explicit Save and on normal exit. Unknown sections, keys and comments are preserved. A fatal error leaves the file as it was.

| Section | Contents |
|---|---|
| `window` | Client size and maximized state |
| `render` | Backend, device, presentation, frame slots, allocations |
| `audio` | Backend, endpoints, gain |
| `vox` | Lead-in signal, timing, level, routing |
| `font` | Font paths, atlas size, gamma |
| `display` | Language, word wrap, scale, font size, frame limit, diagnostics |
| `appearance` | Accent, metrics, animation, interaction |
| `link` | ACK timing, retries, automatic replies |
| `receiver` | Decoder physical mode and transport |
| `codec` | Encoder physical mode, transport, profile, kind |
| `terminal` | Terminal ID, callsign, peer |
| `chat` | Transcript display and presence options |
| `signal` | Spectrum backend and rate |
| `scan` | Mode, timing, grouping, topology, protection, passes |

Documents, WAV, BMP, INI and Dialogue files are written to a temporary sibling, synchronized and renamed over the destination.

The image collection, editor recipes, remembered caption layout, generated PCM, Signal history and received Scan pictures live for the current process.

## Resource ownership and memory

| Owner | Resources |
|---|---|
| Window thread | GUI, renderer, textures, documents, controllers |
| Audio thread | Native handles and buffers |
| Decoder worker | Packet or selective receiver |
| Transfer worker | Outbound session and modulation |
| Dialogue worker | Radio decoding, window synthesis, message, draft and checkpoint files |
| Library worker | Contacts, archive pages, search |
| Scan worker | Source decoding, composition, group synthesis, Scan and control decoding, export |
| Signal worker | Spectrum windows, CPU FFT, replay |
| Codec worker | Text files, generation, inspection, WAV export |

Generation counters discard results of cancelled work. Workers publish owned data; native callbacks only signal completion.

| Storage | Bound |
|---|---:|
| Application PCM pool | 32 blocks of 2048 samples |
| Audio delivery queue | 8 blocks |
| Decoder queue | 8 blocks |
| Dialogue queues | 32 jobs, 32 replies |
| Scan queue | 16 jobs |
| Playback buffer | 16,777,216 samples (32 MiB) |
| Transport payload | 16384 bytes |
| Dialogue outbox | 16 messages |
| Dialogue working history | 128 messages |
| Received Scan pictures | 4 |
| Image collection | 128 rasters (32 MiB at maximum size) |
| Editor Undo/Redo | 32 recipes each |
| Signal PCM history | 960,000 samples |

A prepared Scan plan keeps the PCM of all groups in memory; passes reuse it. One maximum Colour picture stores 98,304 plane samples in about 960 KiB.

## Verification

Embedded tests cover protocol serialization, CRC values, finite-field arithmetic, RS error and erasure budgets, modem round trips, Radio acquisition and successor handling, Dialogue records, envelopes, recovery and file formats, Scan timing, addressing, marker recovery and observation selection, presets, the editor, the collection, spectrum scheduling, native ABI layouts and file replacement.

The tests run on generated PCM. Performance on real audio and RF paths depends on endpoint processing, acoustic coupling, radio filtering, keying delay, signal level and clock accuracy.