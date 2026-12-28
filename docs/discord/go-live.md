# Go Live

Sharing a screen or window with its sound on Discord, and watching others'
streams. The rest of Discord is in [the Discord docs](README.md).

Go Live streams come through Discord's gateway: op 18 starts sharing, op 20
watches someone, op 22 pauses and op 19 ends either. Discord answers with
STREAM_CREATE, naming the RTC server, then STREAM_SERVER_UPDATE with an
endpoint and token. The stream gets a voice connection of its own to that
server, reusing the call's voice session id; a stream waits for that id too,
if this account's voice state arrives after both answers. `yapfast_discord::stream` names
streams by key (`guild:{server}:{channel}:{user}`) and
`Discord::{go_live, watch, end_stream, pause_stream}` run the signalling. Voice
states carry `self_stream`, which shows as a LIVE badge beside the person.
The Stream Start sound plays when the worker reports that the share is live.
Stream Stop plays when a share that went live ends. Both play even
while deafened, at the volume chosen in Sounds.
If the outgoing media connection drops or suffers transient voice close codes
(`4006`, `4009`, `4015`) or heartbeat stalls, the existing capture emits
periodic black keepalive frames while waiting on static screens and retries
with bounded exponential backoff (resetting its failure budget after 60 seconds
of healthy streaming); an expired terminal session is not retried. Stopping the
share still ends the worker and its connection.
Sharing starts from the call's controls or from the voice panel's Share
button, which works wherever the window is; the panel says when the stream
is live and stops it. A click on someone's tile watches their stream, which
then shows large in it; someone who films as well has a second tile for the
stream. A stream being watched starts large, however watching began, and
stays watched in its tile after a click beside it. While the call is off
screen, the large tile's stream or camera, or else the stream being watched,
or this account's own, shows in a corner (`StreamPip`), as Discord's
picture in picture does; clicking `StreamPip` focuses that tile and opens
the call stage even when viewing the voice channel's own text chat (`voice_chat`). STREAM_CREATE and STREAM_UPDATE name a stream's
viewers in `viewer_ids`; Yapfast keeps them for the stream it shares and the one
it watches, and shows them over the stream (`ViewerStack`) and as a count in
the voice panel; a click on it returns to the call. This account's
own stream has a tile of its own, which opens large as others' do, without
watching it through Discord: it shows the worker's preview.

Capture runs in a worker process, `yapfast --stream-worker`, so its buffers take
memory only while sharing; stopping the share ends the worker before closing its
Discord stream, and clears a stale share-connection error. Playing a
video file runs there too (`Job::Play`, `video_player`), which also keeps
FFmpeg's reading of files people sent out of the window's process. Its
frames carry their time, which the seek bar shows.
`stream_worker` starts it with one job as a JSON line and reads its reports
back. On Linux it starts `/proc/self/exe`, the running Yapfast, since Yapfast's path
names a deleted file once a rebuild or update replaces it. Frames reach the UI through `frames`, a triple buffer in shared memory: on Linux, a memory-mapped file in the runtime directory that is unlinked once the worker opens it; on Windows, a named pagefile-backed section (`Local\yapfast-frames-...`) with zero temporary files or disk writes, released once both processes close their handles (while `Writer::open` still accepts a regular file path as fallback).
Screen sharing and watching store packed I420 in those slots, preserving the
original video samples. The UI converts the newest frame directly into a reused
display buffer pool scaled by tile role (native for the focused tile, `360x202`
for strip tiles, `480x270` for PiP, and `1280x720` per stream in a multi-stream
grid), releasing buffers and skipping decoding while the window is minimized or
all stream surfaces are hidden. File playback keeps its RGBA frames and
timestamps, aborting any pending range download if playback stops. On Windows,
each `yapfast --stream-worker` process is attached to a Job Object configured
with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and given a 500 ms stop grace before
forced termination.
The worker's standard error goes to Yapfast's log file. If its output ends
without an `ended` report, as when it crashes, the popup says "Screen sharing
stopped unexpectedly." and Yapfast logs a warning, "the stream worker ended
without saying why", with how it exited (`exit="signal=11 (SIGSEGV)"` on Unix,
the exit code on Windows), the job (`share`, `watch`, `play` or `glance`), the
encoder's `engine` and `codec` from the last stats a share reported, and the
picture `size` (or "up to" the job's bounds before one was reported).
`a_worker_that_dies_says_how` runs a worker script that kills itself, through
`YAPFAST_STREAM_WORKER`, which names the program to start instead of Yapfast.
In a Wayland session, libwebrtc's capturer asks the screen sharing portal what
to share. The portal answers over D-Bus through GLib, so the worker runs GLib's main
context while it waits for the dialog and for frames. Yapfast tells Discord it's
live only once frames flow, so a cancelled dialog shares nothing. Windows has
no such dialog, and libwebrtc uses the portal only on Wayland, so elsewhere,
as on Windows and in an X11 session such as XFCE's, the share menu lists the
screens and windows libwebrtc's capturers find (`stream_worker::shareable`),
and the worker captures the one picked by its id; see the
[Windows guide](../windows-beta.md#go-live-on-windows). On Windows the outgoing
frames include the cursor from the capture backend or WebRTC's cursor composer
only while the OS cursor is visible (hiding hidden, suppressed, fully
transparent, and out-of-window cursors). On X11 the capturers
read the X server, and Yapfast's own windows are listed too.
`stream_worker::portal_picks` makes the choice as libwebrtc does:
`XDG_SESSION_TYPE` starting with `wayland` and `WAYLAND_DISPLAY` set. The
ignored `glances_at_the_listed_screens` and `shares_a_listed_screen_and_window`
list, picture, share and switch between a screen and a window, under Xvfb on
Linux; the latter's comment says what the window there needs.
While live, the voice dock's share button switches what's shared without
ending the stream: the worker starts a second capturer (on Wayland, through
the dialog again) and keeps sending the first one's frames. When the second one
gives a frame, it replaces the first. If the dialog is cancelled, the first
one goes on. The encoder takes the new size on the same connection.
`YAPFAST_STREAM_TEST_PATTERN=1` shares moving colour bars instead of a screen.

A camera can be shared too, such as OBS's virtual camera (v4l2loopback on
Linux, its DirectShow filter on Windows). The share menu lists the cameras
[the call's camera](voice.md#camera-video) lists, under CAMERAS, after the
screens and windows; on Wayland, where the portal picks a screen or window, a
"Screen or window" choice comes first, and switching with no camera listed
goes straight to the dialog. The worker films the camera through the same
capture module (`camera::Camera::open_at`), asking for the stream's
resolution and frame rate rather than the call camera's 720p at 30, and
copies each picture into one buffer it keeps for the next before the encoder
takes it. Switching between a camera and a screen works as between two
screens. `YAPFAST_CAMERA_TEST_PATTERN=1` lists a test pattern camera to share.

Once Discord has started the stream, Yapfast unpauses it with op 22, as
Discord-video-stream does, and the worker gets its server and sends the video
there (`yapfast_discord::stream_connection`). The connection is a call's
(`voice_connection.rs`), on voice gateway version 8 as Discord's clients use:
heartbeats acknowledge the last sequence number, and binary DAVE messages start
with one. It identifies with the stream's RTC server and `video: true`,
discovers its address, then uses `aead_aes256_gcm_rtpsize` transport
encryption. Yapfast offers H264, and AV1 then H265 before it where the GPU
encodes them ([Encoding on the GPU](#encoding-on-the-gpu)), and announces its
size with op 12, again whenever someone connects. H264 frames come from x264 (`vendor/x264-src`,
built from source) through `native/h264.c`, with a keyframe at least every 3 s
and whenever RTCP asks for one; [Choosing the H264
encoder](#choosing-the-h264-encoder) says how it's set up and why. Yapfast also
has VP8 (`native/vp8.c`, still built and tested); every Go Live sender known to
work sends H264. H264 goes as whole NAL units or FU-A fragments, H265 as whole
units or FU fragments (RFC 7798), and AV1 in AOM's [RTP payload
format](https://aomediacodec.github.io/av1-rtp-spec/v1.0.0.html), as
libwebrtc's packetizer sends it: OBU elements without their size fields,
temporal delimiters, tile lists and padding dropped, an element too large
for a packet carried on in the next, OBUs of different layers in packets of
their own, and a keyframe's first packet marked as starting a coded video
sequence (N). A frame with a malformed OBU isn't sent. DAVE leaves an AV1
frame's last OBU without its size, its trailer after it, and receivers keep
it so, since DAVE's decryptor reads the frame as it was sealed. Past the
first eight packets, the sender paces video at 2.5 times the target bitrate
or fast enough to finish the frame within two frame intervals. The sender
queues one frame's packets at a time and polls audio and RTCP while pacing. Yapfast keeps the last 2048 video packets, and when a viewer reports
some lost with a generic NACK (RTCP 205), resends up to 128 of them as
Discord's client does: on the RTX SSRC with RTX's payload type and numbering,
the original sequence number before the payload (RFC 4588), and the repaired
stream id (extension 12) in place of the stream id. An RTCP sender report goes
out every second.

The source list and stream options scroll together when space is limited.
The Go Live or Switch button stays visible below them.

Before sharing, the share button's menu picks a resolution and a frame rate, as
Discord's client asks for them: 720p, 1080p or the screen's own size (up to
4K), at 15, 30 or 60 fps. Its "Higher quality" checkbox, which Discord's client
doesn't have, has x264 work harder on each frame. Yapfast remembers the choice
beside the chosen audio devices (`devices.json`), and starts at 1080p30 without
it. Larger screens, and those of another shape, are scaled down to fit. Yapfast
sends them at the bitrates Discord's client uses: at most 3.5 Mbit/s up to 720p
and 9 Mbit/s above, the cap op 12 announces, with the frame rate as its
`max_framerate`. The controller starts at up to 2.5 Mbit/s. It takes the
minimum of the resolution cap and the server's bandwidth estimate (REMB) as the
upper limit, and keeps at least 500 kbit/s. RTCP receiver reports measure
latency, loss, and the rate the server received. The controller lowers the
encoding target when latency or loss rises and increases it on a clear link.
It limits increases to a share of what the encoder is actually sending. Discord's client allows accounts without Nitro
720p30, but trials 1080p30 at 3.5 or 5 Mbit/s for them. On the CPU capture
path, the worker converts captured frames to I420 with libyuv, scales them with
libyuv's filtering scaler, and encodes those. On Windows with hardware encoding
enabled, screen, display, and window shares (`stream_worker::windows_capture`)
stay on D3D11: `ID3D11VideoProcessorBlt` scales and converts BGRA captures to
limited-range BT.601 NV12 textures on the encoder's shared `ID3D11Device`,
avoiding per-frame GPU-to-CPU readbacks. The local call preview shows the
picture scaled down to 720p while its tile or corner preview is visible (via a
bounded staging `Readback` ring on the GPU path). Hiding both stops local frame
publication and skips GPU readbacks; when the Windows window is unfocused with
no incoming video or camera preview active, background local share preview
refreshes throttle to every 150 ms (`BACKGROUND_PREVIEW_INTERVAL`), waking
immediately on focus or reopening the preview even if a static desktop hasn't
produced a new capture. The outgoing stream and its Discord thumbnail continue
independently. Screen and window capture resume their configured cadence after a
stall without replaying expired deadlines. `YAPFAST_CAPTURE_PROFILE=1` traces the
capture, `gpu_convert_scale`, CPU `convert`/`scale`, `encode`, and
`optional_preview_readback` stages; the Windows trace also reports native
backend and cursor timings.

Discord shows a still of each stream, in the call and to people outside it.
Like Discord's client, Yapfast makes one once the stream connects and the
picture isn't black any more (a screen is black until what's shared draws),
then every 5 minutes: the picture scaled down to fit 512 by 288, a JPEG at
quality 92. The worker reports it as a data URI, and Yapfast uploads it with
`POST /streams/{stream key}/preview`. A failed upload is tried again a minute
later, up to three times; a newer still replaces an upload not done yet, and
stopping the share cancels it.

A shared screen carries the sound every other application plays, as Discord's
client and Vesktop share it; Yapfast's own sound stays out, so viewers never hear
the call echoed back (`stream_audio`, with `audio_io::others` hearing the
applications). On Linux, PulseAudio or PipeWire's
PulseAudio server monitors each application's playback stream on its own
(`pa_stream_set_monitor_stream`, as pavucontrol's level meters do), and
streams from Yapfast's processes are skipped by process id. So are other Discord
clients' (Discord, Vesktop, Equibop, WebCord, Legcord, ArmCord, by application
name or program): with one of them in the call too, its sound echoed the call
back to the people in it. The worker mixes them every 20 ms, waiting until an
application has 40 ms queued and keeping at most 200 ms of each, and encodes
Opus at 64 kbit/s, what Discord's client gives a stream's sound. Frames go out
as plain Opus RTP on the stream's audio SSRC, DAVE-encrypted, with sender
reports, and op 5 marks them as shared sound (speaking flag 2). Nothing is
sent while no application plays. On Windows, WASAPI's process loopback hears
everything but Yapfast's own process tree as one stream, from Windows 10's 2004
update on; it can't leave other Discord clients out. When an in-chat video or
voice message plays in Yapfast's own playback worker (`Worker::play`), that
playback worker PID (`Job::Share.include_audio_pid` and
`Control::IncludeAudioPid`) is captured through a targeted
`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` stream and mixed alongside
other applications without echoing calls, soundboard sounds, or watched Go Live
streams. Other systems share
video only for now, and so does the test pattern. Two ignored tests check the capture against the
machine's sound server with a quiet tone: another process's is heard, and
Yapfast's own is not.

Each video packet carries the one-byte extensions a Discord client sends: a
transport-wide sequence number (id 5), playout delay (6), screen content
type (7) and the stream id `100` (11). The stream id is what ties a packet to
the stream op 12 declared. These ids aren't the ones in Discord's WebRTC
SDP, where 5 is playout delay: with only playout delay as id 5, Discord's
server drops every packet, and viewers time out with error 2012.

DAVE follows songbird's handshake (`dave.rs`) and encrypts each frame once the
group is ready. A stream's MLS group isn't the voice channel's: its id is the
RTC server id minus one, which Discord-video-stream found too. If the server's
proposals or commits name another group, Yapfast moves to it. The vendored
davey's `set_channel_id` keeps the key package already sent, so the streamer's
welcome still opens. Yapfast accepts the people op 11 names into the group, and
also those named in video attributes (op 12) or in the stream key.

With `YAPFAST_LOG=debug`, Yapfast logs every 5 s while sharing what it sent and the
RTCP that came back (`stream sent`): receiver reports with the highest
sequence number Discord's server got and its echo of our sender reports
(`lsr`), its bitrate estimate (REMB), and keyframe requests, and each change
of bitrate. The voice connection logs the voice server's RTCP too, to compare
with a sender Discord accepts. Stream server opcodes are logged
too, except those carrying keys.

Watching works the same way in reverse. Clicking someone's LIVE badge, or their
tile in the call, sends op 20 and starts a worker with a watch job. The worker
connects as a viewer, offers AV1, H265, H264 and VP8 for decoding only (H265
only where it's built, on Linux and Windows), and asks for video with op 15. It
learns the streamer's SSRCs and codec from op 12 and op 14. Inactive video
layers cannot replace the selected source or reserve packet buffers. Among
active layers, the highest advertised quality wins. It then puts RTP
packets back in order (`rtp::Reorder`) and together into frames
(`rtp::Assembler`: VP8 descriptors, H264 single units, STAP-A and FU-A, and
H265 single units, aggregation and fragmentation units, as Annex B; AV1's
OBU elements as OBUs, the last without its size, as DAVE's decryptor needs
it and dav1d takes it). As
Discord's client does, it asks for a missing packet again at once with a
generic NACK, again every 80 ms up to three times, and takes the resend from
the streamer's RTX SSRC (RFC 4588); padding there, which probes the path, is
dropped. Packets after a gap wait for it at most 300 ms. A frame still missing
a packet or its end marker is dropped. An AV1 packet that explicitly starts
a new coded sequence can start a complete recovery frame after a gap. After
loss, a decryption or decoding
error, or a full decoder queue, playback holds the last picture and drops
dependent frames until a keyframe arrives. The connection retries its picture
loss indication at most every 500 ms until a keyframe reaches the decoder,
even if no further video packets arrive. AV1 recovery also recognizes a keyframe
after decryption when it reuses the existing coded sequence. If AV1 or H265
video packets keep arriving for four seconds before the first usable picture,
the viewer retries the media connection once with H264 and VP8. A pause in
incoming video resets the grace period. An unsupported decoded pixel format
also triggers fallback. Once a picture has been decoded, the active source
waits up to 150 ms for a missing packet. It drops damaged frames and passes
subsequent intact frames to the existing decoder while requesting a keyframe.
This lets usable inter frames keep playing during a brief loss. A new source
or codec still starts from a keyframe. If video packets or decoder input
continue without a new picture, the worker requests a keyframe at 1 s,
reasserts the video subscription and resets RTP at 2 s, and reopens the watch
at 4 s. A decoder that received input without output is reset at the second
stage. Startup and gaps with only audio or transport errors use 3 s, 6 s,
and 12 s so codec negotiation and static-screen keepalives can take their usual time. The clock
starts with the first sign of a stall. Streams marked `paused` in STREAM_UPDATE
do not trigger the worker's stall recovery (`Control::StreamPaused`). Transient
media drops while the broadcaster remains live reconnect with bounded
exponential backoff and worker generation guards.

The voice connection tracks heartbeat ACKs (op 6): a heartbeat unanswered for
the smaller of the heartbeat interval and 15 s ends the connection, as does a
voice gateway write that takes longer than 10 s, so a half-open socket never
leaves a stream looking connected. Windows' ICMP "port unreachable" errors on
the connected UDP socket (`ConnectionReset`, `ConnectionRefused`) are ignored
by calls and streams alike. A viewer that has no video SSRC yet still sends a
UDP keepalive every 5 s, so the NAT binding outlives a quiet start. When the
stream's sound keeps arriving but three `op 15` + PLI/FIR reassertions bring
no video, the connection ends and the watch reconnects. After a DAVE commit,
welcome or executed transition the viewer asks for a keyframe; if every video
frame from the streamer fails DAVE decryption for 4 s, the MLS session is
reinitialised with a new key package, and after 8 s the watch reconnects. A
DAVE prepare-epoch above 1 that doesn't match the session's version or epoch
reinitialises it too. A watch retries its stream server locally at most twice
before asking Discord for a fresh one.

The call outlives short gateway outages. While the gateway is offline or
connecting, the call and its watched streams wait up to 30 s; a stream whose
connection drops meanwhile is parked and reopened once the gateway is back.
If the gateway resumed its session, everything carries on; if it came back
with a new READY session, the call rejoins its channel and reopens the
streams whose broadcasters are still live. Only a refused login or the
identify limit ends the call at once. A server's `GUILD_DELETE` with
`unavailable: true` keeps its voice states until GUILD_CREATE replaces them.
Each stream being opened has its own 15 s deadline, so one timing out leaves
the others waiting. Calls take their voice, stream and soundboard events from
a channel of their own (`Discord::voice_live`), which presence updates can't
fill; a lagging receiver logs and carries on. A watch whose broadcaster seems
no longer live is rechecked for 5 s before it stops, and while the
broadcaster is live a watch keeps reconnecting with backoff capped at 20 s.
Restoring the window from its low-memory mode shows each stream's newest
picture at once, even from a worker that reconnected while it was hidden. The connection
sends a receiver report every second
(packets lost, the highest received, and the streamer's last sender report
echoed). With `YAPFAST_LOG=debug` it logs what it received every 5 s (`stream
received`): packets out of order, resent, recovered, given up on, and keyframes
asked for. `YAPFAST_STREAM_LOG=1` reports packet, assembler, decoder, and UI
progress without stream content or account identifiers. The worker also
reports the first picture it publishes after a gap of at least one second,
with the gap duration and whether it resumed on a keyframe. The worker decodes
with libvpx or with the FFmpeg H264 decoder in
libwebrtc's archive (`native/decode.c`), AV1 with the dav1d in the same
archive (`native/av1.c`), a picture out for each frame in, or H265 with the
HEVC decoder of `vendor/ffmpeg-src`'s FFmpeg (`native/hevc.c`), which
libwebrtc's lacks, and writes packed I420 at up to 1440p into the shared frames.
dav1d takes 0.07 of a core for 1080p30 AV1 at 3.6 Mbit/s, against 0.1 for
H265 at the same bitrate. That FFmpeg is built with
its x86-64 assembly, without which H265 took over three times the processor
time. Watching is possible only in the call you're in, so clicking someone
sharing in another channel joins it first, once asked, and watches once the
call is connected; Discord drops a watch sent before. The stream's sound, Opus
on the streamer's audio SSRC, is DAVE-decrypted as audio and played by the
worker through `audio_io.rs` on the call's speakers (`stream_audio::Player`),
about 100 ms queued. Short RTP gaps use Opus packet loss concealment and
late duplicates are skipped. Up to 4 streams can be watched simultaneously in the same
call. Each active stream runs an independent worker process, WebRTC socket,
decoder and shared-memory frame buffer. The gateway manages concurrent op 20
(`STREAM_WATCH`) and op 19 (`STREAM_DELETE`) sessions keyed by stream key. The
receive loop periodically transmits compound RTCP packets containing Receiver
Reports (type 201) and REMB (Receiver Estimated Maximum Bitrate, type 206 fmt 15)
at 15 Mbit/s to satisfy WebRTC Google Congestion Control (GCC) estimators and
prevent stream stalls on Discord's voice servers. Shared memory frame buffers
support up to 2560x1440 without software downscaling, converting decoded I420
frames directly to RGBA via SIMD. In Focus Mode (or single-stream Grid mode),
the focused stream appears at the top, using its latest frame immediately when
switching between streams already being watched. The streamer's avatar or camera stays in
the strip below with the other participants. Avatars and their decorations
share the tile's center. Main participant tiles allow a larger avatar.
The strip can also show unwatched
broadcasters with a LIVE badge and secondary watched streams.
If the outgoing media connection ends and Discord does not supply a
replacement, the existing capture asks for a new stream server. Recovery
attempts are bounded, and Stop Sharing still ends capture immediately.

The View button toggles between Focus and Grid. With multiple watched
streams, Grid lays them out in a balanced 16:9 grid (2 side-by-side, 3 balanced,
4 in 2x2). Broadcaster tiles provide two actions: "Watch stream" (replaces the
currently focused stream) and an eye icon button (adds the stream to active
viewing without replacing current streams).
All watched streams play sound at their own chosen volume, independently of
which stream is focused. Deafen silences the call audio and leaves the watched streams audible. Each stream tile
includes an individual close control that stops only that stream; closing the
focused stream seamlessly re-focuses on the next active stream. Yapfast's
workers play as "Yapfast", which sharing
leaves out, so a stream you watch never reaches one you share. Watching a
stream from Discord's own client works: H264 with DAVE. Discord's client shows
Yapfast's stream at 1080p with its sound, without the call's.

The fake server (`testing/fake_discord.ts`) checks what a stream sends, without
DAVE, and streams its recordings to viewers; its header lists the controls
that add a viewer or change a stream's codec.

## Stream controls, effects and clips

Right-click the video for controls specific to that stream. A watched
stream has its own volume, independent of the person's voice. Right-click
the avatar for the participant menu. Opening either menu leaves your
subscriptions unchanged.

**Settings → Plugins → Stream Effects** enables controls without changing
the picture. Set them in the share picker before **Go Live**, or right-click
your own video and choose **Stream effects** while sharing. Cancelling the
picker discards the draft. Custom FPS is independent of the usual 15/30/60
selection. Height presets preserve the source ratio. In **Stream effects**
choose **Custom size** and drag the width and height sliders. Both show
pixels. The picture updates during a drag and saves on release. Use the
arrow keys for 2 px steps or choose **600 × 2000** in one click.
**Lock ratio** links the sliders. The swap button exchanges the dimensions
when the new height fits within 2160 px.
**Auto** restores the normal size. **Local preview** scales only your view.
**Bypass** restores your usual frame rate and picture. JPEG Damage
quantizes 8×8 cosine coefficients and filters chroma independently.
Pixelation and blur operate on the reconstructed frame. On
Windows, picture effects use an I420 readback before encoding. FPS alone
leaves the accelerated path available.

**Stream Clips** keeps roughly 30 seconds of the selected stream, starting
at a decodable keyframe. Use the scissors to save the time before the click.
Newly enabling the plugin selects stream audio, your sent microphone and
audible callers. Existing stream-only installations can add voices in
Plugins. Turn all three sources off for silent video. Enabling a source
starts its history then. Disabling it drops pending audio for future clips.

The microphone contribution includes voice effects, censor tones and pads
sent to the call. Local previews, Discord Soundboard and the extra Voice
Echo copy are excluded. Call audio stays in memory until a save and never
joins the live Go Live track. **Open** in the saved notice uses the finished
file. H.264 saves as MP4, HEVC as MKV, and VP8, VP9 and AV1 as WebM.

## Choosing the H264 encoder

OpenH264, in libwebrtc's archive, doesn't suit Go Live: on anything that moves
it drops frames rather than lower their quality, and with frame skipping off
its rate control runs far past the target.

x264 encodes every frame within the bitrate. `native/h264.c` uses its superfast
preset, or faster with "Higher quality", tuned for zero latency (a frame out
for each frame in, no B-frames or lookahead, a slice for each of up to four
threads), in Main profile, which Discord's client sends (profile-level-id
`4d0033`). Superfast is the default because it costs little processor time;
faster takes about twice as much for about NVENC's quality. Adaptive
quantization is off: it was the one setting that helped both screens and games
against x264's defaults. The bitrate peaks at the target over half a second's
buffer; a second's buffer let a second reach twice the cap, and a two-frame
buffer starved keyframes. Capped CRF ran past Discord's cap.

## Encoding on the GPU

With "Encode streams with the GPU" in Settings, Advanced, on unless turned off,
a stream's H264 goes to the graphics card's encoder where it has one:
`native/hwenc.c` opens FFmpeg's NVENC encoder, then on Windows its AMF one
(AMD) and on Linux its VA-API one (AMD and Intel), and x264 when none opens.
On Windows, desktop/display/window shares (`stream_worker::windows_capture`)
initialize a multithreaded COM apartment (`COINIT_MULTITHREADED`) and
per-monitor DPI awareness (`DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`), then
share one `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` `ID3D11Device` between GPU
capture (DXGI Desktop Duplication for screens/displays, `Windows.Graphics.Capture`
for windows), `ID3D11VideoProcessorBlt`, and FFmpeg's `AV_PIX_FMT_D3D11`
encoder (`av_hwframe_ctx` allocating single-slice `NV12`
`D3D11_BIND_RENDER_TARGET` surfaces via `d3d11va_alloc_single`, avoiding
invalid D3D11 NV12 RTV array textures while pooling textures cleanly for
`*_nvenc` / `*_amf`). If the shared source closes, sharing ends cleanly instead
of dropping to CPU capture. On the CPU path (camera/file/test-pattern shares or
D3D11 fallback), NVENC first opens a D3D11 device on the NVIDIA adapter to
avoid a dedicated CUDA context, trying CUDA if D3D11 cannot open. Hardware
encoding stays on by default because it takes almost no processor time and
looks better than x264 at low bitrates; Intel graphics encode with x264 on
Windows so far. The setting lives in `layout.json` and reaches the worker with
each `Job::Share`; the camera stays on x264. When a GPU encoder rejects an
offered codec during a stream, the remaining codecs down to H264 are tried
before falling back to CPU capture/`x264` on the existing sender with a
keyframe. The worker logs which encoder each stream got ("encoding the stream",
`engine` and `codec`), and for each codec none opened for, why each GPU encoder
failed ("no GPU encoder opened"). The call's Stream tab shows the encoder and
the codec Discord chose ([Voice](voice.md)).

FFmpeg is built from `vendor/ffmpeg-src` into the one binary, with only its
hardware encoders and every symbol prefixed so it can't meet the FFmpeg
inside libwebrtc. NVIDIA's driver, AMD's AMF runtime and libva load only
when an encoder opens: the binary starts without any of them, and needs
NVIDIA's driver 520 or newer for NVENC, and for AMF an AMD driver with AMF
1.5.2 or newer, from about May 2026 on; an older one fails to open, and x264
encodes.

VA-API tries each render node (`/dev/dri/renderD128` on) with the libva
driver its kernel driver calls for: radeonsi for amdgpu, iHD then i965 for
Intel's. Naming it overrides `LIBVA_DRIVER_NAME`, which NixOS and others set
to `nvidia` for browsers, and which would otherwise load NVIDIA's decoding-only
driver for every GPU, AMD's and Intel's too. NVIDIA's nodes are skipped:
NVENC encodes there. NixOS keeps libva itself off the library path, so the
Nix package's wrapper and the dev shell put it there (`runtimeLibraries` in
`nix/native.nix`); it's no build input, or webrtc-sys would build LiveKit's
own VA-API encoder into libwebrtc. The AppImage takes the system's libva,
and the Arch package lists it as optional.

The settings match x264's where they can: low-latency tuning (NVENC's p4
preset, `ll`; AMF's `lowlatency` usage and balanced preset), no B-frames, a
frame out for each frame in, Main profile, keyframes every 3 seconds and when
asked, and variable bitrate capped at the target over half a second, which
leaves a calm screen below the cap rather than padding it. NVENC, AMF and
VA-API change their bitrate as they run, without the IDR frame FFmpeg would
insert, with a patch to FFmpeg for each (AMF's sets the target, peak and buffer
on the running encoder). "Higher quality" changes nothing on the GPU: NVENC's
slowest preset looked no better than p4.

Where the GPU's encoder encodes AV1 or H265, the stream offers them too,
first, AV1 before H265, as Discord's client orders them: each looks better
than the one after it at the same bitrate. When the stream starts, the
worker opens each to see that it opens, and keeps the first: an encoder
FFmpeg has isn't enough, the GPU and its driver must encode the codec. There
is no AV1 encoder on the processor, so with "Encode streams with the GPU"
off, the stream offers H264 alone. Discord picks the codec Yapfast offers
first that every viewer's client decodes (op 4's `video_codec`), and when
someone who can't decode it starts watching, switches the stream with op
14; Yapfast then opens the other encoder and starts it with a keyframe,
dropping frames still in the old codec. When AV1 or H265 fails mid-stream,
or doesn't open again for a new size or after a switch, Yapfast withdraws
it with its own op 14 `codecs`, marking it not to encode, and goes on in the
next codec offered, H264 last. Another Yapfast watching keeps the stream in
AV1 or H265. Which of Discord's own clients decode H265 and AV1 isn't
checked yet.

AV1 encodes on NVIDIA's RTX 40 series and newer (`av1_nvenc`), on AMD's
RX 7000 series and newer and the Radeon 700M graphics, through AMF on
Windows (`av1_amf`) and through Mesa's radeonsi on Linux (`av1_vaapi`), and
on Intel's Arc and Core Ultra graphics through VA-API (iHD) on Linux. GPUs
before those have no AV1 encoder, so the stream offers H265 and H264. On an
RX 7900 XTX with AMD's driver 32.0.31041.1004 on Windows, `native/hwenc.c`,
built on its own with FFmpeg's Windows build, encoded with `av1_amf`,
`h264_amf` and `hevc_amf`, forced keyframes and a bitrate change included,
and dav1d decoded the AV1; a whole Yapfast hasn't run there yet, nor AV1 on
Linux, NVIDIA's or Intel's. The packetizer was checked against libaom's AV1
of the test recording, which dav1d decodes to the same pictures after the
packets are put back together, and against DAVE, which decrypts it.

AMD's RX 7000 series codes AV1 in blocks of 64 by 16 pixels, and the
picture's size rounds up: 320x180 came out as 320x192, and AMD gives
1920x1080 as 1920x1082. FFmpeg hands the crop on beside the stream, which
RTP can't carry, so viewers may see the extra rows at the bottom; sizes
such as 1280x720 fit the blocks. See AMD's [alignment
documentation](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/wiki/AV1-Encoder#av1-specific-api)
and [the issue about it](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/issues/423).
The Stream tab gives the size Yapfast encodes, before the rounding.

Wine has no AMF runtime, so there AMF fails to open and x264 encodes.

## Viewer diagnostics

While watching a Go Live stream, the watch worker computes 1-second rolling
decoded video statistics (`Report::Watching(WatchStats)`: codec, resolution,
FPS, and estimated receive bitrate) and stores them in `voice::State::watch_stats`.
Hovering an active watched stream tile displays a compact diagnostic pill
(for example `H264 · 1920×1080 · 60 FPS · 4.2 Mbps`) in the top-left corner;
reconnecting or stopping the watch clears the badge immediately.
