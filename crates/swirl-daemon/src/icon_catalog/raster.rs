use std::borrow::Cow;
use std::io::Cursor;
use std::sync::Arc;

use image::codecs::{jpeg::JpegDecoder, webp::WebPDecoder};
use image::{DynamicImage, ImageDecoder, metadata::Orientation};
use jxl_bitstream::{
    Bitstream,
    container::{ContainerParser, ParseEvent},
};
use jxl_frame::FrameContext;
use jxl_oxide::{
    AllocTracker, EnumColourEncoding, Frame, FrameHeader, ImageHeader, InitializeResult, JxlImage,
    JxlThreadPool, RenderingIntent,
};
use jxl_oxide_common::Bundle;

use super::{
    ColorType, IconFailureReason as Failure, MAX_ENCODED_ICON_BYTES, PreparedIcon,
    resize_premultiplied_rgba, samples_to_premultiplied_rgba, target_size,
    validate_source_dimensions,
};

const JXL_CODESTREAM: &[u8] = b"\xff\x0a";
const JXL_CONTAINER: &[u8] = b"\0\0\0\x0cJXL \x0d\x0a\x87\x0a";
// JPEG XL uses floating-point color planes and scratch buffers during rendering.
const MAX_JXL_WORKING_BYTES: usize = 128 * 1024 * 1024;

pub(super) enum RasterFormat {
    Jpeg,
    Webp,
    JpegXl,
}

impl RasterFormat {
    pub(super) fn detect(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
            Some(Self::Webp)
        } else if bytes.starts_with(JXL_CODESTREAM) || bytes.starts_with(JXL_CONTAINER) {
            Some(Self::JpegXl)
        } else {
            None
        }
    }

    pub(super) fn prepare(self, bytes: &[u8], scale: i32) -> Result<PreparedIcon, Failure> {
        let target = target_size(scale)?;
        match self {
            Self::Jpeg => {
                let mut decoder =
                    JpegDecoder::new(Cursor::new(bytes)).map_err(|_| Failure::MalformedImage)?;
                check_dimensions(decoder.dimensions())?;
                let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
                prepare_image(decoder, orientation, target)
            }
            Self::Webp => {
                let bytes = checked_webp_riff(bytes)?;
                let decoder =
                    WebPDecoder::new(Cursor::new(bytes)).map_err(|_| Failure::MalformedImage)?;
                let dimensions = decoder.dimensions();
                check_dimensions(dimensions)?;
                check_webp_frame(bytes, dimensions, decoder.has_animation())?;
                let orientation = webp_chunk(&bytes[12..], *b"EXIF")?
                    .and_then(Orientation::from_exif_chunk)
                    .unwrap_or(Orientation::NoTransforms);
                prepare_image(decoder, orientation, target)
            }
            Self::JpegXl => prepare_jpeg_xl(bytes, target),
        }
    }
}

fn check_dimensions((width, height): (u32, u32)) -> Result<(), Failure> {
    validate_source_dimensions(f64::from(width), f64::from(height))
}

fn prepare_image(
    decoder: impl ImageDecoder,
    orientation: Orientation,
    target: u32,
) -> Result<PreparedIcon, Failure> {
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| Failure::MalformedImage)?;
    image.apply_orientation(orientation);
    let color = sample_color_type(image.color().channel_count())?;
    let rgba = samples_to_premultiplied_rgba(image.as_bytes(), color, false)?;
    resize_premultiplied_rgba(&rgba, image.width(), image.height(), target)
}

fn sample_color_type(channels: u8) -> Result<ColorType, Failure> {
    match channels {
        1 => Ok(ColorType::Grayscale),
        2 => Ok(ColorType::GrayscaleAlpha),
        3 => Ok(ColorType::Rgb),
        4 => Ok(ColorType::Rgba),
        _ => Err(Failure::UnsupportedFormat),
    }
}

fn check_webp_frame(bytes: &[u8], canvas: (u32, u32), animated: bool) -> Result<(), Failure> {
    let (lossy, dimensions) = if animated {
        let frame = webp_chunk(&bytes[12..], *b"ANMF")?.ok_or(Failure::MalformedImage)?;
        let header = frame.get(..16).ok_or(Failure::MalformedImage)?;
        let width = u32::from_le_bytes([header[6], header[7], header[8], 0]) + 1;
        let height = u32::from_le_bytes([header[9], header[10], header[11], 0]) + 1;
        check_dimensions((width, height))?;
        let (chunk, rest) = split_webp_chunk(&frame[16..])?;
        let lossy = match &chunk.tag {
            b"VP8 " => Some(chunk.payload),
            b"VP8L" => None,
            b"ALPH" => {
                let (chunk, _) = split_webp_chunk(rest)?;
                if &chunk.tag != b"VP8 " {
                    return Err(Failure::MalformedImage);
                }
                Some(chunk.payload)
            }
            _ => return Err(Failure::MalformedImage),
        };
        (lossy, (width, height))
    } else {
        (webp_chunk(&bytes[12..], *b"VP8 ")?, canvas)
    };

    // A lossy payload declares its own size. image-webp can allocate for that size
    // before comparing it to the canvas or animation frame dimensions.
    if let Some(frame) = lossy {
        let header = frame.get(..10).ok_or(Failure::MalformedImage)?;
        if header[0] & 1 != 0 || header[3..6] != [0x9d, 0x01, 0x2a] {
            return Err(Failure::MalformedImage);
        }
        let width = u32::from(u16::from_le_bytes([header[6], header[7]]) & 0x3fff);
        let height = u32::from(u16::from_le_bytes([header[8], header[9]]) & 0x3fff);
        check_dimensions((width, height))?;
        if (width, height) != dimensions {
            return Err(Failure::MalformedImage);
        }
    }
    Ok(())
}

fn checked_webp_riff(bytes: &[u8]) -> Result<&[u8], Failure> {
    let header = bytes.first_chunk::<8>().ok_or(Failure::MalformedImage)?;
    let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
    let body = bytes
        .get(8..)
        .and_then(|body| body.get(..size))
        .ok_or(Failure::MalformedImage)?;
    let mut chunks = body.get(4..).ok_or(Failure::MalformedImage)?;
    while !chunks.is_empty() {
        // Bound metadata lengths before the decoder reads EXIF.
        (_, chunks) = split_webp_chunk(chunks)?;
    }
    Ok(&bytes[..8 + size])
}

fn webp_chunk(mut bytes: &[u8], tag: [u8; 4]) -> Result<Option<&[u8]>, Failure> {
    while !bytes.is_empty() {
        let (chunk, rest) = split_webp_chunk(bytes)?;
        if chunk.tag == tag {
            return Ok(Some(chunk.payload));
        }
        bytes = rest;
    }
    Ok(None)
}

struct WebpChunk<'a> {
    tag: [u8; 4],
    payload: &'a [u8],
}

fn split_webp_chunk(bytes: &[u8]) -> Result<(WebpChunk<'_>, &[u8]), Failure> {
    let (tag, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or(Failure::MalformedImage)?;
    let (size, remaining) = rest
        .split_first_chunk::<4>()
        .ok_or(Failure::MalformedImage)?;
    let size = u32::from_le_bytes(*size) as usize;
    let (payload, rest) = remaining
        .split_at_checked(size)
        .ok_or(Failure::MalformedImage)?;
    // RIFF chunks are padded to an even offset. Padding is excluded from size.
    let rest = rest.get(size % 2..).ok_or(Failure::MalformedImage)?;
    Ok((WebpChunk { tag: *tag, payload }, rest))
}

fn jpeg_xl_codestream(bytes: &[u8]) -> Result<Cow<'_, [u8]>, Failure> {
    if bytes.starts_with(JXL_CODESTREAM) {
        return Ok(Cow::Borrowed(bytes));
    }

    // Skip auxiliary boxes so the decoder never expands compressed metadata.
    let mut parser = ContainerParser::new();
    let mut codestream = Cow::Borrowed(&[][..]);
    for event in parser.feed_bytes(bytes) {
        if let ParseEvent::Codestream(part) = event.map_err(|_| Failure::MalformedImage)? {
            if codestream.is_empty() {
                codestream = Cow::Borrowed(part);
            } else {
                codestream.to_mut().extend_from_slice(part);
            }
        }
    }
    if !codestream.starts_with(JXL_CODESTREAM) {
        return Err(Failure::MalformedImage);
    }
    Ok(codestream)
}

fn jpeg_xl_first_frame(
    bytes: &[u8],
    tracker: &AllocTracker,
) -> Result<(Arc<ImageHeader>, usize), Failure> {
    let mut bits = Bitstream::new(bytes);
    let header = ImageHeader::parse(&mut bits, ()).map_err(|_| Failure::MalformedImage)?;
    check_dimensions((
        header.width_with_orientation(),
        header.height_with_orientation(),
    ))?;
    if let Some(preview) = &header.metadata.preview {
        check_dimensions((preview.width, preview.height))?;
    }
    if header.metadata.colour_encoding.want_icc() {
        // The codec's allocation tracker covers frame buffers. Its ICC reader
        // has separate limits, so bound both lengths before it expands the profile.
        let encoded_size = bits
            .clone()
            .read_u64()
            .map_err(|_| Failure::MalformedImage)?;
        if encoded_size > MAX_ENCODED_ICON_BYTES as u64 {
            return Err(Failure::EncodedSourceTooLarge);
        }
        let profile = jxl_color::icc::read_icc(&mut bits).map_err(|_| Failure::MalformedImage)?;
        check_jpeg_xl_icc_size(&profile)?;
    }
    let header = Arc::new(header);
    let context = FrameContext {
        image_header: Arc::clone(&header),
        tracker: Some(tracker),
        pool: JxlThreadPool::none(),
    };
    if header.metadata.preview.is_some() {
        skip_jpeg_xl_frame(&mut bits, &context)?;
    }
    loop {
        if skip_jpeg_xl_frame(&mut bits, &context)? {
            return Ok((header, bits.num_read_bits() / 8));
        }
    }
}

fn skip_jpeg_xl_frame(
    bits: &mut Bitstream<'_>,
    context: &FrameContext<'_>,
) -> Result<bool, Failure> {
    bits.zero_pad_to_byte()
        .map_err(|_| Failure::MalformedImage)?;
    // Cropped or reference frames can have dimensions independent of the canvas.
    // Check them before Frame::parse allocates its group table.
    let header = FrameHeader::parse(&mut bits.clone(), &context.image_header)
        .map_err(|_| Failure::MalformedImage)?;
    check_dimensions((header.width, header.height))?;
    let frame = Frame::parse(bits, context.clone()).map_err(|_| Failure::MalformedImage)?;
    let length = frame
        .toc()
        .total_byte_size()
        .checked_mul(8)
        .ok_or(Failure::MalformedImage)?;
    bits.skip_bits(length)
        .map_err(|_| Failure::MalformedImage)?;
    Ok(header.is_keyframe())
}

fn check_jpeg_xl_icc_size(profile: &[u8]) -> Result<(), Failure> {
    // The encoded ICC stream starts with the decoded size as a base-128 varint.
    let mut decoded_size = 0;
    for (index, &byte) in profile.iter().take(3).enumerate() {
        decoded_size |= usize::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return if decoded_size <= MAX_ENCODED_ICON_BYTES {
                Ok(())
            } else {
                Err(Failure::EncodedSourceTooLarge)
            };
        }
    }
    Err(Failure::EncodedSourceTooLarge)
}

fn prepare_jpeg_xl(bytes: &[u8], target: u32) -> Result<PreparedIcon, Failure> {
    let codestream = jpeg_xl_codestream(bytes)?;
    let tracker = AllocTracker::with_limit(MAX_JXL_WORKING_BYTES);
    let (header, first_frame_end) = jpeg_xl_first_frame(&codestream, &tracker)?;
    let associated_alpha = header
        .metadata
        .ec_info
        .iter()
        .find_map(jxl_oxide::image::ExtraChannelInfo::alpha_associated)
        .unwrap_or(false);

    let mut uninitialized = JxlImage::builder().alloc_tracker(tracker).build_uninit();
    let prefix = codestream
        .get(..first_frame_end)
        .ok_or(Failure::MalformedImage)?;
    uninitialized
        .feed_bytes(prefix)
        .map_err(|_| Failure::MalformedImage)?;
    let InitializeResult::Initialized(mut image) = uninitialized
        .try_init()
        .map_err(|_| Failure::MalformedImage)?
    else {
        return Err(Failure::MalformedImage);
    };
    let encoding = if image.pixel_format().is_grayscale() {
        EnumColourEncoding::gray_srgb(RenderingIntent::Relative)
    } else {
        EnumColourEncoding::srgb(RenderingIntent::Relative)
    };
    image.request_color_encoding(encoding);

    let render = image.render_frame(0).map_err(|_| Failure::MalformedImage)?;
    let mut stream = render.stream();
    let (width, height) = (stream.width(), stream.height());
    if (width, height) != (image.width(), image.height()) {
        return Err(Failure::MalformedImage);
    }
    let channels = u8::try_from(stream.channels()).map_err(|_| Failure::UnsupportedFormat)?;
    let color = sample_color_type(channels)?;
    let sample_count = (width * height * u32::from(channels)) as usize;
    let mut samples = vec![0_u8; sample_count];
    if stream.write_to_buffer(&mut samples) != sample_count {
        return Err(Failure::MalformedImage);
    }
    let rgba = samples_to_premultiplied_rgba(&samples, color, associated_alpha)?;
    resize_premultiplied_rgba(&rgba, width, height, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_webp_chunks_past_the_declared_riff_boundary() {
        let mut bytes = include_bytes!("../../tests/fixtures/icons/landscape-lossy.webp").to_vec();
        let riff_size = u32::try_from(bytes.len()).unwrap();
        bytes[4..8].copy_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"EXIF");
        bytes.extend_from_slice(&20_u32.to_le_bytes());
        assert_eq!(
            RasterFormat::Webp.prepare(&bytes, 1),
            Err(Failure::MalformedImage)
        );
    }

    #[test]
    fn rejects_inconsistent_lossy_webp_frame_dimensions() {
        for (fixture, expected) in [
            (
                include_bytes!("../../tests/fixtures/icons/landscape-lossy.webp").as_slice(),
                Failure::SourceDimensionsTooLarge,
            ),
            (
                include_bytes!("../../tests/fixtures/icons/animated-lossy.webp").as_slice(),
                Failure::SourceDimensionsTooLarge,
            ),
        ] {
            let mut bytes = fixture.to_vec();
            let vp8 = bytes.windows(4).position(|tag| tag == b"VP8 ").unwrap();
            bytes[vp8 + 14..vp8 + 16].copy_from_slice(&2049_u16.to_le_bytes());
            assert_eq!(RasterFormat::Webp.prepare(&bytes, 1), Err(expected));
        }
    }

    #[test]
    fn jpeg_xl_requires_a_complete_first_frame_and_ignores_later_frames() {
        let bytes = include_bytes!("../../tests/fixtures/icons/animated.jxl");
        let tracker = AllocTracker::with_limit(MAX_JXL_WORKING_BYTES);
        let (_, first_frame_end) = jpeg_xl_first_frame(bytes, &tracker).unwrap();
        assert!(first_frame_end < bytes.len());
        let prepared = RasterFormat::JpegXl.prepare(bytes, 1).unwrap();
        assert_eq!(
            RasterFormat::JpegXl.prepare(&bytes[..first_frame_end], 1),
            Ok(prepared)
        );
        assert_eq!(
            RasterFormat::JpegXl.prepare(&bytes[..first_frame_end - 1], 1),
            Err(Failure::MalformedImage)
        );
    }
}
