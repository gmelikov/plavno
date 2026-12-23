use super::*;
use anyhow::ensure;
use symphonia::core::{
    codecs::CODEC_TYPE_OPUS,
    errors::Error,
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    units::TimeBase,
};
use symphonia_format_mkv::MkvReader;

const RATE: u32 = 48_000;
const PREROLL: Duration = Duration::from_millis(80);

struct InputStream(StreamReader, Option<u64>);

impl Read for InputStream {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.0.read(data)
    }
}
impl Seek for InputStream {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.0.seek(from)
    }
}
impl MediaSource for InputStream {
    fn is_seekable(&self) -> bool {
        self.1.is_some()
    }
    fn byte_len(&self) -> Option<u64> {
        self.1
    }
}

pub(super) struct Webm {
    reader: MkvReader,
    decoder: opus::Decoder,
    progress: Arc<Progress>,
    track: u32,
    time_base: TimeBase,
    duration: Option<Duration>,
    channels: u16,
    skip: usize,
    pcm: Vec<f32>,
    offset: usize,
    end: usize,
}

impl Webm {
    pub(super) fn open(input: StreamReader, len: Option<u64>) -> Result<Self> {
        let progress = input.progress.clone();
        let stream = MediaSourceStream::new(Box::new(InputStream(input, len)), Default::default());
        let reader = MkvReader::try_new(stream, &Default::default())?;
        let track = reader
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec == CODEC_TYPE_OPUS)
            .context("Missing Opus track in WebM")?;
        let params = &track.codec_params;
        let header = params.extra_data.as_deref().context("Missing OpusHead")?;
        ensure!(
            header.len() >= 19 && header.starts_with(b"OpusHead") && header[18] == 0,
            "Unsupported Opus header"
        );
        let channels = match header[9] {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            _ => anyhow::bail!("Unsupported Opus channels"),
        };
        let mut decoder = opus::Decoder::new(RATE, channels)?;
        decoder.set_gain(i16::from_le_bytes([header[16], header[17]]).into())?;
        let channels = u16::from(header[9]);
        let skip = usize::from(u16::from_le_bytes([header[10], header[11]]));
        let time_base = params.time_base.context("Missing WebM time base")?;
        Ok(Self {
            track: track.id,
            duration: params.n_frames.map(|n| time_base.calc_time(n).into()),
            time_base,
            reader,
            decoder,
            progress,
            channels,
            skip,
            // Opus packets contain at most 120 ms at 48 kHz.
            pcm: vec![0.0; 5760 * usize::from(channels)],
            offset: 0,
            end: 0,
        })
    }

    fn refill(&mut self) -> Result<bool> {
        loop {
            let packet = match self.reader.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(false);
                }
                Err(e) => return Err(e.into()),
            };
            if packet.track_id() != self.track {
                continue;
            }
            ensure!(!packet.buf().is_empty(), "Empty Opus packet");
            let frames = self
                .decoder
                .decode_float(packet.buf(), &mut self.pcm, false)?;
            if self.skip >= frames {
                self.skip -= frames;
                continue;
            }
            self.offset = self.skip * usize::from(self.channels);
            self.skip = 0;
            self.end = frames * usize::from(self.channels);
            return Ok(true);
        }
    }
}

impl Iterator for Webm {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.offset == self.end {
            match self.refill() {
                Ok(true) => {}
                Ok(false) => return None,
                Err(_) => {
                    self.progress
                        .error
                        .lock()
                        .unwrap()
                        .get_or_insert_with(|| "Failed to decode WebM/Opus audio".into());
                    return None;
                }
            }
        }
        let sample = self.pcm[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for Webm {
    fn channels(&self) -> u16 {
        self.channels
    }
    fn sample_rate(&self) -> u32 {
        RATE
    }
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }

    // Plavno opens a fresh decoder for each seek. Warm up Opus before emitting PCM.
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let start = if pos <= PREROLL {
            Duration::ZERO
        } else {
            let seek = self
                .reader
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Time {
                        time: (pos - PREROLL).into(),
                        track_id: Some(self.track),
                    },
                )
                .map_err(|e| rodio::source::SeekError::Other(Box::new(e)))?;
            self.time_base.calc_time(seek.actual_ts).into()
        };
        self.skip += (pos.saturating_sub(start).as_secs_f64() * f64::from(RATE)).round() as usize;
        Ok(())
    }
}
