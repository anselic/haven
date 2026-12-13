# audiofile

Reading and writing audio files in haven.

| Format | Read | Write |
|---|---|---|
| WAV: PCM 8/16/24/32-bit, float 32/64-bit, `WAVE_FORMAT_EXTENSIBLE` | yes | yes |
| MP3: MPEG-1/2/2.5 Layer III, CBR/VBR, gapless (LAME/Info tag) | yes | no |

Every decoder returns the same `Audio`: interleaved `f32` samples in
`[-1, 1]`, the sample rate and the channel count.

```hv
import audiofile
import audiofile/wav

fn main() -> i32 {
    let song = audiofile::read("song.mp3") else(e) {
        println(e.message())
        return 1
    }
    wav::write("song.wav", &song, Pcm24) else(e) {
        println(e.message())
        return 1
    }
    return 0
}
```

## Installation

Add the following to your `vestry.toml`:
```
[dependencies]
audiofile = { sysroot = true }
```

## Tests

`vestry run` in `tests/` decodes byte fixtures and the MP3 files in
`tests/data/` and exits non-zero on any failure.

`src/mp3/tables.hv` holds the standard tables of ISO/IEC 11172-3 and 13818-3
(Huffman codes, scalefactor bands, synthesis window); it was generated from
those tables and is not meant to be edited by hand.

## License
This project is licensed under the MIT license. See the [LICENSE](LICENSE) for details.
