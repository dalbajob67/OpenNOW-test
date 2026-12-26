//! Hardware H.264 decode through VitaSDK's public `sceAvcdec` API.
//!
//! AVCDEC writes into a caller-provided picture. The picture is configured for
//! 16-bit RGB565 output and a physically contiguous CDRAM-backed decoder frame
//! buffer. The resulting pixels are borrowed until the next decode call, so the
//! render loop does not need to copy a full frame for every packet.
#![cfg(target_os = "vita")]

use std::ffi::c_void;

use anyhow::{bail, Result};

use crate::vita::{
    CdramBlock, SceAvcdecArrayPicture, SceAvcdecAu, SceAvcdecBuf, SceAvcdecCtrl,
    SceAvcdecDecoderInfo, SceAvcdecFrameOptionRGBA, SceAvcdecPicture,
    SceAvcdecQueryDecoderInfo, SceVideodecQueryInitInfoHwAvcdec, SceVideodecTimeStamp,
    SCE_AVCDEC_PIXELFORMAT_RGBA565, SCE_VIDEODEC_TYPE_HW_AVCDEC,
};

pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1080;
const AVCDEC_NUM_REF_FRAMES: u32 = 1;
const AU_PTS_STEP: u64 = 1500;

pub struct VideoDecoder {
    ctrl: SceAvcdecCtrl,
    /// CDRAM backing `ctrl.frameBuf`; it must outlive the decoder.
    _block: CdramBlock,
    rgb: Vec<u8>,
    width: u32,
    height: u32,
    next_au_seq: u64,
    library_inited: bool,
}

pub struct DecodedFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// RGB565 little-endian pixels, row-major, `width * height * 2` bytes.
    pub rgb565: &'a [u8],
}

impl VideoDecoder {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if width == 0
            || height == 0
            || width > MAX_WIDTH
            || height > MAX_HEIGHT
            || width % 2 != 0
            || height % 2 != 0
        {
            bail!("unsupported AVCDEC dimensions {width}x{height}");
        }
        // A module that is already resident is harmless; initialization below
        // remains the authoritative error check.
        let _ = crate::vita::load_avcdec_module();
        let init_info = SceVideodecQueryInitInfoHwAvcdec {
            size: std::mem::size_of::<SceVideodecQueryInitInfoHwAvcdec>() as u32,
            horizontal: width,
            vertical: height,
            numOfRefFrames: AVCDEC_NUM_REF_FRAMES,
            numOfStreams: 1,
        };
        let result = unsafe {
            crate::vita::sceVideodecInitLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC, &init_info)
        };
        if result < 0 {
            bail!("sceVideodecInitLibrary failed: 0x{result:08x}");
        }
        let query = SceAvcdecQueryDecoderInfo {
            horizontal: width,
            vertical: height,
            numOfRefFrames: AVCDEC_NUM_REF_FRAMES,
        };
        let mut decoder_info: SceAvcdecDecoderInfo = unsafe { std::mem::zeroed() };
        let result = unsafe {
            crate::vita::sceAvcdecQueryDecoderMemSize(
                SCE_VIDEODEC_TYPE_HW_AVCDEC,
                &query,
                &mut decoder_info,
            )
        };
        if result < 0 || decoder_info.frameMemSize == 0 {
            unsafe { crate::vita::sceVideodecTermLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC) };
            bail!("sceAvcdecQueryDecoderMemSize failed: 0x{result:08x}");
        }
        let block = CdramBlock::alloc("opennow-vdec", decoder_info.frameMemSize as usize)
            .map_err(|error| anyhow::anyhow!("CDRAM frame buffer alloc failed: 0x{error:08x}"))?;
        let mut ctrl: SceAvcdecCtrl = unsafe { std::mem::zeroed() };
        ctrl.frameBuf = SceAvcdecBuf {
            pBuf: block.base(),
            size: block.size() as u32,
        };
        let result = unsafe {
            crate::vita::sceAvcdecCreateDecoder(SCE_VIDEODEC_TYPE_HW_AVCDEC, &mut ctrl, &query)
        };
        if result < 0 {
            unsafe { crate::vita::sceVideodecTermLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC) };
            bail!("sceAvcdecCreateDecoder failed: 0x{result:08x}");
        }
        let rgb = vec![0_u8; (width * height * 2) as usize];
        Ok(Self {
            ctrl,
            _block: block,
            rgb,
            width,
            height,
            next_au_seq: 0,
            library_inited: true,
        })
    }

    /// Submits one H.264 access unit. `Ok(None)` means the decoder retained the
    /// access unit and has not produced a picture yet.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<DecodedFrame<'_>>> {
        if access_unit.is_empty() || access_unit.len() > u32::MAX as usize {
            bail!("invalid H.264 access-unit size");
        }
        let input_pts = self.next_au_seq.saturating_mul(AU_PTS_STEP);
        self.next_au_seq = self.next_au_seq.saturating_add(1);
        let timestamp = SceVideodecTimeStamp {
            upper: (input_pts >> 32) as u32,
            lower: input_pts as u32,
        };
        let au = SceAvcdecAu {
            pts: timestamp,
            dts: timestamp,
            es: SceAvcdecBuf {
                pBuf: access_unit.as_ptr() as *mut c_void,
                size: access_unit.len() as u32,
            },
        };

        // The public AVCDEC API expects the output layout to be supplied by the
        // caller. framePitch is measured in pixels for the 16-bit format.
        let mut picture: SceAvcdecPicture = unsafe { std::mem::zeroed() };
        picture.size = std::mem::size_of::<SceAvcdecPicture>() as u32;
        picture.frame.pixelType = SCE_AVCDEC_PIXELFORMAT_RGBA565;
        picture.frame.framePitch = self.width;
        picture.frame.frameWidth = self.width;
        picture.frame.frameHeight = self.height;
        picture.frame.horizontalSize = self.width;
        picture.frame.verticalSize = self.height;
        unsafe {
            picture.frame.opt.rgba = SceAvcdecFrameOptionRGBA {
                alpha: 0xff,
                // BT.709 matches the HD color profile used by GFN.
                cscCoefficient: 1,
                reserved: [0; 14],
            };
        }
        picture.frame.pPicture = [self.rgb.as_mut_ptr().cast(), std::ptr::null_mut()];
        let mut picture_ptr: *mut SceAvcdecPicture = &mut picture;
        let mut pictures = SceAvcdecArrayPicture {
            numOfOutput: 0,
            numOfElm: 1,
            pPicture: &mut picture_ptr,
        };
        let result = unsafe { crate::vita::sceAvcdecDecode(&self.ctrl, &au, &mut pictures) };
        if result < 0 {
            bail!("sceAvcdecDecode failed: 0x{result:08x}");
        }
        if pictures.numOfOutput == 0 {
            return Ok(None);
        }
        if picture.frame.pixelType != SCE_AVCDEC_PIXELFORMAT_RGBA565
            || picture.frame.frameWidth != self.width
            || picture.frame.frameHeight != self.height
        {
            bail!("AVCDEC returned an unexpected output layout");
        }
        Ok(Some(DecodedFrame {
            width: self.width,
            height: self.height,
            rgb565: &self.rgb,
        }))
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        unsafe {
            crate::vita::sceAvcdecDeleteDecoder(&mut self.ctrl);
            if self.library_inited {
                crate::vita::sceVideodecTermLibrary(SCE_VIDEODEC_TYPE_HW_AVCDEC);
            }
        }
    }
}
