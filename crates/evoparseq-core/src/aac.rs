//! Documented Media Foundation AAC-LC / PCM16 transform adapter. All COM
//! interfaces remain on the audio thread; only owned audio bytes cross it.
use anyhow::{ensure, Context, Result};
use std::mem::ManuallyDrop;
use windows::Win32::{Media::MediaFoundation::*, System::Com::*};

const MAX_SAMPLE: u32 = 16 * 1024;
// The Microsoft decoder advertises a 49152-byte worst-case output buffer even
// for stereo. Honor its documented GetOutputStreamInfo size; keep actual audio
// samples and network packets separately bounded.
const MAX_BUFFER: u32 = 64 * 1024;
struct Runtime;
impl Runtime {
    unsafe fn open() -> Result<Self> {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        if let Err(error) = MFStartup(MF_VERSION, MFSTARTUP_FULL) {
            CoUninitialize();
            return Err(error.into());
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}
struct Activations {
    list: *mut Option<IMFActivate>,
    count: u32,
}
impl Drop for Activations {
    fn drop(&mut self) {
        unsafe {
            if !self.list.is_null() {
                for i in 0..self.count {
                    std::ptr::drop_in_place(self.list.add(i as usize));
                }
                CoTaskMemFree(Some(self.list.cast()));
            }
        }
    }
}
pub struct Output {
    pub bytes: Vec<u8>,
    pub timestamp_100ns: i64,
}
pub struct Codec {
    transform: IMFTransform,
    activation: IMFActivate,
    encode: bool,
    _runtime: Runtime,
}
impl Drop for Codec {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activation.ShutdownObject();
        }
    }
}
unsafe fn media(aac: bool) -> Result<IMFMediaType> {
    let media = MFCreateMediaType()?;
    media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    media.SetGUID(
        &MF_MT_SUBTYPE,
        if aac {
            &MFAudioFormat_AAC
        } else {
            &MFAudioFormat_PCM
        },
    )?;
    media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
    media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48000)?;
    media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    if aac {
        media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 16000)?;
        media.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // Raw access units avoid an ADTS parser.
        media.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
    } else {
        media.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        media.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 192000)?;
    }
    Ok(media)
}
impl Codec {
    pub fn open(encode: bool) -> Result<Self> {
        unsafe {
            let runtime = Runtime::open()?;
            let mut activations = Activations {
                list: std::ptr::null_mut(),
                count: 0,
            };
            let pcm = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            };
            let aac = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };
            MFTEnumEx(
                if encode {
                    MFT_CATEGORY_AUDIO_ENCODER
                } else {
                    MFT_CATEGORY_AUDIO_DECODER
                },
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(if encode { &pcm } else { &aac }),
                Some(if encode { &aac } else { &pcm }),
                &mut activations.list,
                &mut activations.count,
            )?;
            ensure!(
                activations.count > 0 && activations.count <= 64 && !activations.list.is_null(),
                "AAC transform unavailable"
            );
            let mut selected = None;
            let mut last_error = None;
            for i in 0..activations.count {
                let Some(activation) = (&*activations.list.add(i as usize)).as_ref() else {
                    continue;
                };
                let candidate = (|| -> Result<IMFTransform> {
                    let transform: IMFTransform = activation.ActivateObject()?;
                    let (mut inputs, mut outputs) = (0, 0);
                    transform.GetStreamCount(&mut inputs, &mut outputs)?;
                    ensure!(inputs == 1 && outputs == 1, "unsupported AAC stream layout");
                    let input = media(!encode)?;
                    let output = media(encode)?;
                    if encode {
                        transform.SetOutputType(0, &output, 0)?;
                        transform.SetInputType(0, &input, 0)?;
                    } else {
                        // Documented HEAACWAVEINFO suffix (12 bytes), then
                        // AudioSpecificConfig: AAC-LC, 48 kHz, stereo. raw AAC
                        // samples use this fixed session format.
                        input.SetBlob(
                            &MF_MT_USER_DATA,
                            &[0, 0, 0x29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x90],
                        )?;
                        transform
                            .SetInputType(0, &input, 0)
                            .context("AAC decoder input type")?;
                        transform
                            .SetOutputType(0, &output, 0)
                            .context("AAC decoder output type")?;
                    }
                    if let Ok(attributes) = transform.GetAttributes() {
                        let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                    }
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    Ok(transform)
                })();
                match candidate {
                    Ok(transform) => {
                        selected = Some((transform, activation.clone()));
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        let _ = activation.ShutdownObject();
                    }
                }
            }
            let (transform, activation) = selected.with_context(|| {
                format!(
                    "no AAC-LC transform accepted 48 kHz stereo PCM16 / raw AAC: {last_error:?}"
                )
            })?;
            Ok(Self {
                transform,
                activation,
                encode,
                _runtime: runtime,
            })
        }
    }
    pub fn push(
        &mut self,
        bytes: &[u8],
        timestamp_100ns: i64,
        duration_100ns: i64,
    ) -> Result<Vec<Output>> {
        unsafe {
            ensure!(
                !bytes.is_empty() && bytes.len() <= MAX_SAMPLE as usize,
                "invalid audio sample size"
            );
            let sample = MFCreateSample()?;
            let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            if target.is_null() {
                let _ = buffer.Unlock();
                anyhow::bail!("null audio buffer");
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), target, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(timestamp_100ns)?;
            sample.SetSampleDuration(duration_100ns)?;
            let mut outputs = self.read()?;
            self.transform.ProcessInput(0, &sample, 0)?;
            outputs.extend(self.read()?);
            Ok(outputs)
        }
    }
    unsafe fn read(&mut self) -> Result<Vec<Output>> {
        let mut outputs = Vec::new();
        for _ in 0..16 {
            let info = self.transform.GetOutputStreamInfo(0)?;
            ensure!(
                info.cbSize <= MAX_BUFFER,
                "oversized audio output buffer: {}",
                info.cbSize
            );
            let allocated = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
                None
            } else {
                let sample = MFCreateSample()?;
                let buffer = if info.cbAlignment > 0 {
                    ensure!(
                        info.cbAlignment.is_power_of_two(),
                        "invalid audio buffer alignment"
                    );
                    MFCreateAlignedMemoryBuffer(info.cbSize.max(1), info.cbAlignment - 1)?
                } else {
                    MFCreateMemoryBuffer(info.cbSize.max(1))?
                };
                sample.AddBuffer(&buffer)?;
                Some(sample)
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(allocated),
                ..Default::default()
            };
            let result = self
                .transform
                .ProcessOutput(0, std::slice::from_mut(&mut output), &mut 0);
            let sample = ManuallyDrop::take(&mut output.pSample);
            drop(ManuallyDrop::take(&mut output.pEvents));
            match result {
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(outputs),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE && !self.encode => {
                    self.transform.SetOutputType(0, &media(false)?, 0)?;
                    continue;
                }
                other => other?,
            }
            let sample = sample.context("missing audio output sample")?;
            let timestamp_100ns = sample.GetSampleTime()?;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut bytes = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut bytes, None, Some(&mut length))?;
            if bytes.is_null() || length == 0 || length > MAX_SAMPLE {
                let _ = buffer.Unlock();
                anyhow::bail!("invalid audio output");
            }
            let owned = std::slice::from_raw_parts(bytes, length as usize).to_vec();
            buffer.Unlock()?;
            outputs.push(Output {
                bytes: owned,
                timestamp_100ns,
            });
        }
        anyhow::bail!("excessive audio output backlog")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn real_aac_lc_raw_roundtrip_keeps_stereo_format_and_timestamps() {
        let mut encoder = Codec::open(true).unwrap();
        let mut decoder = Codec::open(false).unwrap();
        let pcm: Vec<u8> = (0..1024)
            .flat_map(|i| {
                let value =
                    ((i as f64 * 440. * std::f64::consts::TAU / 48000.).sin() * 10000.) as i16;
                value.to_le_bytes().into_iter().chain(value.to_le_bytes())
            })
            .collect();
        let mut encoded = 0;
        let mut decoded = 0;
        let mut decoded_frames = 0;
        for i in 0..12 {
            for packet in encoder
                .push(
                    &pcm,
                    i * 1024 * 10_000_000 / 48000,
                    1024 * 10_000_000 / 48000,
                )
                .unwrap()
            {
                assert!(!packet.bytes.is_empty() && packet.bytes.len() <= 8192);
                encoded += 1;
                for output in decoder
                    .push(
                        &packet.bytes,
                        packet.timestamp_100ns,
                        1024 * 10_000_000 / 48000,
                    )
                    .unwrap()
                {
                    assert!(!output.bytes.is_empty() && output.bytes.len().is_multiple_of(4));
                    assert!(output.timestamp_100ns >= 0);
                    decoded += 1;
                    decoded_frames += output.bytes.len() / 4;
                }
            }
        }
        assert!(
            encoded >= 8 && decoded_frames >= 8 * 1024,
            "encoded={encoded} decoded={decoded} frames={decoded_frames}"
        );
    }
}
