use crate::encoder::output_size;
use anyhow::{Context, Result};
use std::mem::ManuallyDrop;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::core::Interface;

/// Capture target: full primary monitor or a specific window by title.
#[derive(Debug, Clone)]
pub enum CaptureTarget {
    PrimaryMonitor,
    WindowTitle(String),
}

/// A captured frame from the desktop.
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    /// NV12 (what encoders take, 1.5 bytes a pixel) when the GPU converted it,
    /// otherwise BGRA.
    pub nv12: bool,
    pub data: Vec<u8>,
}

/// GPU-agnostic screen/game capture using Direct3D 11 + DXGI Desktop Duplication.
/// Works on NVIDIA, AMD, Intel, and integrated GPUs.
pub struct DxgiCapturer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    /// Wanted frame height, 0 for the screen's own.
    wanted_height: u32,
    converter: Option<Converter>,
    /// Set if this GPU cannot convert, so BGRA is passed on instead.
    no_converter: bool,
    width: u32,
    height: u32,
}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];

            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("Failed to create D3D11 device")?;

            let device = device.context("D3D11 device was null")?;
            let context = context.context("D3D11 context was null")?;

            let dxgi_device: IDXGIDevice = device.cast()?;
            let adapter: IDXGIAdapter = dxgi_device.GetAdapter()?;
            let output = adapter.EnumOutputs(0).context("No DXGI output found")?;
            let output1: IDXGIOutput1 = output.cast()?;

            let duplication = output1
                .DuplicateOutput(&device)
                .context("Failed to duplicate DXGI output")?;

            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                wanted_height: 0,
                converter: None,
                no_converter: false,
                width: 0,
                height: 0,
            })
        }
    }

    /// Shrinks frames to this height on the GPU, before they are copied out.
    pub fn scale_to(&mut self, height: u32) {
        self.wanted_height = height;
        self.converter = None;
        self.staging = None;
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Captures the next frame if available within `timeout_ms`.
    /// Returns `Ok(None)` on timeout.
    pub fn capture_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;

            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    anyhow::bail!("DXGI desktop duplication access lost (mode switch/UAC)");
                }
                Err(e) => return Err(e.into()),
            }

            // Mouse-only updates leave the picture unchanged; skip the copy.
            if frame_info.LastPresentTime == 0 && self.staging.is_some() {
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            }

            let result = (|| -> Result<CapturedFrame> {
                let resource = resource.context("Acquired null DXGI resource")?;
                let tex: ID3D11Texture2D = resource.cast()?;

                let mut desc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut desc);
                let previous = (self.width, self.height);
                self.width = desc.Width;
                self.height = desc.Height;

                let resized = (desc.Width, desc.Height) != previous;
                if resized {
                    self.converter = None;
                    self.staging = None;
                }
                if self.converter.is_none() && !self.no_converter {
                    let (w, h) = output_size(desc.Width, desc.Height, self.wanted_height);
                    // NV12 needs even dimensions.
                    match Converter::new(&self.device, &self.context, &desc, (w & !1, h & !1)) {
                        Ok(c) => self.converter = Some(c),
                        Err(e) => {
                            tracing::warn!("GPU conversion unavailable ({e:#})");
                            self.no_converter = true;
                        }
                    }
                    self.staging = None;
                }
                let (source, out_w, out_h, format) = match &self.converter {
                    Some(c) => (c.convert(&tex)?, c.size.0, c.size.1, DXGI_FORMAT_NV12),
                    None => (&tex, desc.Width, desc.Height, DXGI_FORMAT_B8G8R8A8_UNORM),
                };
                let nv12 = self.converter.is_some();

                if self.staging.is_none() {
                    let staging_desc = D3D11_TEXTURE2D_DESC {
                        Width: out_w,
                        Height: out_h,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: desc.SampleDesc,
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut staging = None;
                    self.device
                        .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                    self.staging = staging;
                }

                let staging = self.staging.as_ref().unwrap();
                self.context.CopyResource(staging, source);
                let data = read_back(&self.context, staging, (out_w, out_h), nv12)?;

                Ok(CapturedFrame {
                    width: out_w,
                    height: out_h,
                    nv12,
                    data,
                })
            })();

            let _ = self.duplication.ReleaseFrame();
            result.map(Some)
        }
    }
}

/// Copies a staging texture into memory without the row padding.
unsafe fn read_back(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    (width, height): (u32, u32),
    nv12: bool,
) -> Result<Vec<u8>> {
    // NV12 is a full-size brightness plane followed by a half-height colour plane.
    let (row_bytes, rows) = if nv12 {
        (width as usize, height as usize * 3 / 2)
    } else {
        (width as usize * 4, height as usize)
    };
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let mut data = Vec::with_capacity(row_bytes * rows);
        for y in 0..rows {
            let row = (mapped.pData as *const u8).add(y * pitch);
            data.extend_from_slice(std::slice::from_raw_parts(row, row_bytes));
        }
        context.Unmap(staging, 0);
        Ok(data)
    }
}

/// Turns BGRA into NV12, resizing if asked, with the GPU's video processor.
struct Converter {
    size: (u32, u32),
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    /// Our copy of the source: duplication textures cannot be read directly.
    input: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &D3D11_TEXTURE2D_DESC,
        (width, height): (u32, u32),
    ) -> Result<Self> {
        unsafe {
            let video: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: source.Width,
                InputHeight: source.Height,
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ..Default::default()
            };
            let enumerator = video.CreateVideoProcessorEnumerator(&content)?;
            let processor = video.CreateVideoProcessor(&enumerator, 0)?;
            // Full-range RGB in; BT.709 limited-range YUV out, as the encoder is told.
            let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let yuv = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: (1 << 2) | (1 << 4),
            };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &yuv);

            let texture = |width, height, format| -> Result<ID3D11Texture2D> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut made = None;
                device.CreateTexture2D(&desc, None, Some(&mut made))?;
                made.context("CreateTexture2D returned null")
            };
            let input = texture(source.Width, source.Height, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            let output = texture(width, height, DXGI_FORMAT_NV12)?;

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut input_view = None;
            video.CreateVideoProcessorInputView(
                &input,
                &enumerator,
                &in_desc,
                Some(&mut input_view),
            )?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut output_view = None;
            video.CreateVideoProcessorOutputView(
                &output,
                &enumerator,
                &out_desc,
                Some(&mut output_view),
            )?;

            Ok(Self {
                size: (width, height),
                context: context.clone(),
                video_context,
                processor,
                input,
                input_view: input_view.context("No video input view")?,
                output,
                output_view: output_view.context("No video output view")?,
            })
        }
    }

    /// Returns the converted copy of `source`, valid until the next call.
    fn convert(&self, source: &ID3D11Texture2D) -> Result<&ID3D11Texture2D> {
        unsafe {
            self.context.CopyResource(&self.input, source);
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result?;
        }
        Ok(&self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1080p red-over-blue texture converted to 720p NV12 by the GPU.
    fn convert_red_over_blue() -> Vec<u8> {
        let (w, h) = (1920u32, 1080u32);
        // Top half red, bottom half blue (BGRA).
        let pixels: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                if i / w < h / 2 {
                    [0, 0, 255, 255]
                } else {
                    [255, 0, 0, 255]
                }
            })
            .collect();
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
            let (device, context) = (device.unwrap(), context.unwrap());
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let initial = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr() as *const _,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut source = None;
            device
                .CreateTexture2D(&desc, Some(&initial), Some(&mut source))
                .unwrap();

            let converter = Converter::new(&device, &context, &desc, (1280, 720)).unwrap();
            let small = converter.convert(&source.unwrap()).unwrap();
            (desc.Width, desc.Height) = (1280, 720);
            desc.Format = DXGI_FORMAT_NV12;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            context.CopyResource(&staging, small);
            read_back(&context, &staging, (1280, 720), true).unwrap()
        }
    }

    #[test]
    fn gpu_conversion_survives_recording_with_the_right_colours() {
        let data = convert_red_over_blue();
        assert_eq!(data.len(), 1280 * 720 * 3 / 2);
        let t0 = std::time::Instant::now();
        let mut rec = crate::encoder::Recorder::new(5, 30, 4_000_000).unwrap();
        for i in 0..30u64 {
            let frame = CapturedFrame {
                width: 1280,
                height: 720,
                nv12: true,
                data: data.clone(),
            };
            rec.push_frame(frame, t0 + std::time::Duration::from_millis(i * 33))
                .unwrap();
        }
        let path = std::env::temp_dir().join(format!("rm_nv12_{}.mp4", std::process::id()));
        rec.snapshot(t0 + std::time::Duration::from_secs(1))
            .unwrap()
            .write(&path)
            .unwrap();
        let image = &crate::thumbnail::frames_at(&path, &[0], 320).unwrap()[0];
        std::fs::remove_file(&path).unwrap();
        let (w, h) = (image.width() as usize, image.height() as usize);
        let at = |y: usize| image.as_slice()[y * w + w / 2];
        let (top, bottom) = (at(h / 4), at(h * 3 / 4));
        assert!(top.r > 235 && top.g < 25 && top.b < 25, "top {top:?}");
        assert!(bottom.b > 235 && bottom.g < 25 && bottom.r < 25, "bottom {bottom:?}");
    }
}
