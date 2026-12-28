// node extension/test/yt-core.test.js
const assert = require("assert");
const { parseStream, videoIdOf, buildOptions, markOtherFormats, cleanYoutubeTitle } = require("../yt-core.js");

const base = "https://rr3---sn-abc.googlevideo.com/videoplayback?expire=1&id=o-AB&pot=TOKEN&n=xyz&sig=S";
const url = (itag, mime, clen, dur, extra = "") =>
  `${base}&itag=${itag}&mime=${encodeURIComponent(mime)}&clen=${clen}&dur=${dur}&range=0-65535&rn=3&rbuf=0${extra}`;

// parsing strips the piece parameters and keeps the unlock tokens
const v = parseStream(url(137, "video/mp4", 150000000, "212.3"));
assert.strictEqual(v.itag, 137);
assert.strictEqual(v.h, 1080);
assert.strictEqual(v.size, 150000000);
assert.strictEqual(v.dur, 212);
assert(!v.url.includes("range="), "range removed");
assert(!v.url.includes("rn="), "rn removed");
assert(v.url.includes("pot=TOKEN") && v.url.includes("sig=S") && v.url.includes("n=xyz"));
assert.deepStrictEqual(parseStream(base + "&itag=137&sabr=1"), { sabr: true });
assert.strictEqual(parseStream("https://example.com/videoplayback?itag=1"), null);

// ids
assert.strictEqual(videoIdOf("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10"), "dQw4w9WgXcQ");
assert.strictEqual(videoIdOf("https://www.youtube.com/shorts/abcDEF12345"), "abcDEF12345");
assert.strictEqual(videoIdOf("https://youtu.be/xyz123"), "xyz123");

// options: ad (dur 15) ignored, mp4 paired with m4a, webm with webm audio
const streams = {};
for (const s of [
  url(137, "video/mp4", 150e6, "212.3"),
  url(136, "video/mp4", 70e6, "212.3"),
  url(248, "video/webm", 120e6, "212.3"),
  url(140, "audio/mp4", 3.4e6, "212.3"),
  url(251, "audio/webm", 3.6e6, "212.3"),
  url(137, "video/mp4", 9e6, "15.0"), // ad
  url(140, "audio/mp4", 0.2e6, "15.0"), // ad audio
].map(parseStream)) streams[`${s.itag}_${s.dur}`] = s;

const opts = buildOptions(streams);
assert.strictEqual(opts[0].quality, "1080p");
assert(opts[0].videoUrl.includes("itag=137") && opts[0].videoUrl.includes("dur=212"));
assert(opts[0].audioUrl.includes("itag=140"));
const webm = opts.find((o) => o.ext === "webm");
assert(webm.audioUrl.includes("itag=251"));
const audioOnly = opts[opts.length - 2];
assert.strictEqual(audioOnly.quality, "audio");
assert.strictEqual(audioOnly.audioUrl, null);
// the MP3 choice: same sound, the app makes the MP3 file
const mp3 = opts[opts.length - 1];
assert.strictEqual(mp3.key, "audio|MP3");
assert.strictEqual(mp3.ext, "mp3");
assert.strictEqual(mp3.videoUrl, audioOnly.videoUrl);
assert(mp3.size > 0 && mp3.duration === 212);
// the resolution in plain words
assert.strictEqual(opts[0].tag, "Full HD");
assert(opts[0].label.startsWith("1080p Full HD"));
const { qualityTag } = require("../yt-core.js");
assert.deepStrictEqual([4320, 2160, 1440, 1080, 720, 480, 0].map(qualityTag), ["8K", "4K", "2K", "Full HD", "HD", "SD", ""]);
assert(opts.every((o) => !o.videoUrl.includes("dur=15")), "ad streams must be ignored");

// no audio captured yet -> only progressive or nothing
assert.deepStrictEqual(buildOptions({ a: parseStream(url(137, "video/mp4", 1, "10")) }), []);

// several sound tracks: the original language wins over a translated one
{
  const tracks = {};
  for (const s of [
    url(137, "video/mp4", 9, "50"),
    url(140, "audio/mp4", 5, "50", "&xtags=acont%3Ddubbed-auto%3Alang%3Den-US"),
    url(140, "audio/mp4", 5, "50", "&xtags=acont%3Doriginal%3Alang%3Dar"),
  ].map(parseStream)) tracks[`${s.itag}_${s.dur}_${s.lang}`] = s;
  const o = buildOptions(tracks);
  assert(o[0].audioUrl.includes("lang%3Dar"), "original Arabic track, not the dubbed one");
}

assert.strictEqual(cleanYoutubeTitle("(3) My video: part 1 - YouTube"), "My video_ part 1");

// markOtherFormats: 1 primary per height (non-AV1 > MP4 > WebM > MKV > fps > size), audio & non-res stay primary
{
  const input = [
    { key: "1080p60|MP4 AV1", quality: "1080p60", ext: "mp4", codec: "AV1", size: 200e6, label: "1080p60 Full HD · MP4 AV1" },
    { key: "1080p60|WEBM", quality: "1080p60", ext: "webm", codec: "VP9", size: 250e6, label: "1080p60 Full HD · WEBM" },
    { key: "1080p60|MP4", quality: "1080p60", ext: "mp4", codec: "H.264", size: 300e6, label: "1080p60 Full HD · MP4" },
    { key: "1080p|MP4", quality: "1080p", ext: "mp4", codec: "H.264", size: 220e6, label: "1080p Full HD · MP4" },
    { key: "720p|WEBM", quality: "720p", ext: "webm", codec: "VP9", size: 100e6, label: "720p HD · WEBM" },
    { key: "720p|MP4", quality: "720p", ext: "mp4", codec: "H.264", size: 90e6, label: "720p HD · MP4" },
    { key: "480p|MP4 AV1", quality: "480p", ext: "mp4", codec: "AV1", size: 40e6, label: "480p SD · MP4 AV1" },
    { key: "480p|WEBM", quality: "480p", ext: "webm", codec: "VP9", size: 50e6, label: "480p SD · WEBM" },
    { key: "WATERMARKED|MP4+A", quality: "WATERMARKED", ext: "mp4", codec: "H.264", size: 20e6, label: "WATERMARKED · MP4" },
    { key: "audio|M4A", quality: "audio", ext: "m4a", codec: "", size: 3e6, label: "Audio only · M4A" },
    { key: "audio|MP3", quality: "mp3", ext: "mp3", codec: "", size: 4e6, label: "Audio · MP3 192k" },
  ];
  const snapshot = JSON.stringify(input);
  const grouped = markOtherFormats(input);
  assert.strictEqual(JSON.stringify(input), snapshot, "markOtherFormats must not mutate input");
  const primaryKeys = grouped.filter((o) => !o.other).map((o) => o.key);
  const otherKeys = grouped.filter((o) => o.other).map((o) => o.key);
  assert.deepStrictEqual(primaryKeys, ["1080p60|MP4", "720p|MP4", "480p|WEBM", "WATERMARKED|MP4+A", "audio|M4A", "audio|MP3"]);
  assert.deepStrictEqual(otherKeys, ["1080p60|MP4 AV1", "1080p60|WEBM", "1080p|MP4", "720p|WEBM", "480p|MP4 AV1"]);

  // single variant per resolution: nothing marked other
  const single = [
    { key: "1080p|MP4", quality: "1080p", ext: "mp4", codec: "H.264", size: 100 },
    { key: "720p|MP4", quality: "720p", ext: "mp4", codec: "H.264", size: 50 },
    { key: "audio|M4A", quality: "audio", ext: "m4a", codec: "", size: 10 },
  ];
  assert(markOtherFormats(single).every((o) => o.other === false));
}

console.log("yt-core: all tests passed;", opts.map((o) => o.label).join(" | "));
