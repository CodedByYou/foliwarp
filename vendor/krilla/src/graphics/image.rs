//! Creating and using bitmap images.
//!
//! krilla allows you to add bitmap images to your PDF very easily.
//! The currently supported formats include
//! - PNG
//! - JPG
//! - GIF
//! - WEBP
//! - Custom image formats via [`CustomImage`]

use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::io::{Cursor, Read};
use std::ops::DerefMut;
use std::sync::Arc;

use pdf_writer::{Chunk, Finish, Name, Ref};
use png::{BitDepth, ColorType, Transformations};
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::JpegDecoder;

use crate::configure::ValidationError;
use crate::error::{KrillaError, KrillaResult};
use crate::graphics::color::DEVICE_GRAY;
use crate::graphics::color::{cmyk, luma, rgb};
use crate::graphics::icc::{GenericICCProfile, ICCBasedColorSpace, ICCProfile};
use crate::serialize::SerializeContext;
use crate::stream::{deflate_encode, FilterStreamBuilder};
use crate::util::{set_colorspace, Deferred, NameExt, SipHashable};
use crate::Data;

/// The number of bits per color component.
#[derive(Debug, Hash, Eq, PartialEq, Copy, Clone)]
pub enum BitsPerComponent {
    /// Eight bits per component.
    Eight,
    /// Sixteen bits per component.
    Sixteen,
}

impl BitsPerComponent {
    fn as_u8(&self) -> u8 {
        match self {
            BitsPerComponent::Eight => 8,
            BitsPerComponent::Sixteen => 16,
        }
    }
}

/// The color space of the image.
#[derive(Debug, Hash, Eq, PartialEq, Copy, Clone)]
pub enum ImageColorspace {
    /// The RGB color space.
    Rgb,
    /// The luma color space.
    Luma,
    /// The CMYK color space.
    Cmyk,
}

impl ImageColorspace {
    fn num_components(&self) -> u8 {
        match self {
            ImageColorspace::Luma => 1,
            ImageColorspace::Rgb => 3,
            ImageColorspace::Cmyk => 4,
        }
    }

    fn matches_icc_profile(&self, profile: &GenericICCProfile) -> bool {
        match self {
            ImageColorspace::Rgb => matches!(profile, GenericICCProfile::Rgb(_)),
            ImageColorspace::Luma => matches!(profile, GenericICCProfile::Luma(_)),
            ImageColorspace::Cmyk => matches!(profile, GenericICCProfile::Cmyk(_)),
        }
    }
}

impl TryFrom<ColorSpace> for ImageColorspace {
    type Error = ();

    fn try_from(value: ColorSpace) -> Result<Self, Self::Error> {
        match value {
            ColorSpace::RGB => Ok(ImageColorspace::Rgb),
            ColorSpace::RGBA => Ok(ImageColorspace::Rgb),
            ColorSpace::YCbCr => Ok(ImageColorspace::Rgb),
            ColorSpace::Luma => Ok(ImageColorspace::Luma),
            ColorSpace::LumaA => Ok(ImageColorspace::Luma),
            ColorSpace::YCCK => Ok(ImageColorspace::Cmyk),
            ColorSpace::CMYK => Ok(ImageColorspace::Cmyk),
            _ => Err(()),
        }
    }
}

struct SampledRepr {
    color_channel: Vec<u8>,
    alpha_channel: Option<Vec<u8>>,
    bits_per_component: BitsPerComponent,
    // Bytes per pixel of the PNG row predictor, or 0 for raw rows.
    color_predictor: u8,
    alpha_predictor: u8,
}

struct JpegRepr {
    deflated: bool,
    data: Data,
    bits_per_component: BitsPerComponent,
    invert_cmyk: bool,
}

enum Repr {
    Sampled(SampledRepr),
    Jpeg(JpegRepr),
}

fn sampled(color: (Vec<u8>, u8), alpha: Option<(Vec<u8>, u8)>, bits: BitsPerComponent) -> Repr {
    Repr::Sampled(SampledRepr {
        color_channel: color.0,
        color_predictor: color.1,
        alpha_predictor: alpha.as_ref().map_or(0, |a| a.1),
        alpha_channel: alpha.map(|a| a.0),
        bits_per_component: bits,
    })
}

impl Repr {
    fn bits_per_component(&self) -> BitsPerComponent {
        match self {
            Repr::Sampled(s) => s.bits_per_component,
            Repr::Jpeg(j) => j.bits_per_component,
        }
    }
}

/// A trait for custom images, which you can use if the
/// current methods provided by krilla (JPEG/PNG/WEBP/GIF) images
/// are not suitable for your own purpose.
///
/// Note that a struct implementing this trait should be cheap to
/// hash and clone, otherwise performance might be bad!
pub trait CustomImage: Hash + Clone + Send + Sync + 'static {
    /// Return the raw bytes of the color channel.
    fn color_channel(&self) -> &[u8];
    /// Return the raw bytes of the alpha channel, if available.
    fn alpha_channel(&self) -> Option<&[u8]>;
    /// Return the bits per component of the image.
    fn bits_per_component(&self) -> BitsPerComponent;
    /// Return the dimensions of the image.
    fn size(&self) -> (u32, u32);
    /// Return the ICC profile of the image, if available.
    fn icc_profile(&self) -> Option<&[u8]>;
    /// Return the color space of the image.
    fn color_space(&self) -> ImageColorspace;
}

struct ImageMetadata {
    size: (u32, u32),
    color_space: ImageColorspace,
    has_alpha: bool,
    bits_per_component: BitsPerComponent,
    icc: Option<GenericICCProfile>,
}

struct ImageRepr {
    inner: Deferred<Result<Repr, String>>,
    metadata: ImageMetadata,
    sip: u128,
    interpolate: bool,
}

impl ImageRepr {
    fn size(&self) -> (u32, u32) {
        self.metadata.size
    }

    fn icc(&self) -> Option<GenericICCProfile> {
        self.metadata.icc.clone()
    }

    fn color_space(&self) -> ImageColorspace {
        self.metadata.color_space
    }
}

impl Debug for ImageRepr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "ImageRepr {{..}}")
    }
}

impl Hash for ImageRepr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.sip.hash(state);
    }
}

impl PartialEq for ImageRepr {
    fn eq(&self, other: &Self) -> bool {
        self.sip == other.sip
    }
}

impl Eq for ImageRepr {}

/// A bitmap image.
///
/// This type is cheap to hash and clone, but expensive to create.
#[derive(Debug, Hash, Eq, PartialEq, Clone)]
pub struct Image(Arc<ImageRepr>);

impl Image {
    /// Create a new bitmap image from a `.png` file.
    pub fn from_png(data: Data, interpolate: bool) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let metadata = png_metadata(data.as_ref())?;

        // Omit invalid images before registering any page resources.
        let inner = Deferred::new(move || decode_png(data.as_ref()));
        if let Err(error) = inner.wait() {
            return Err(error.clone());
        }
        Ok(Self(Arc::new(ImageRepr {
            inner,
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Create a new bitmap image from a `.jpg` file.
    pub fn from_jpeg(data: Data, interpolate: bool) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let metadata = jpeg_metadata(data.as_ref())?;

        Ok(Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || decode_jpeg(data)),
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Cache the encoded mask, including its optional outer Flate stream.
    /// This is for generated shadow masks with repeated constant DCT blocks.
    #[doc(hidden)]
    pub fn from_shadow_mask(data: Data) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let metadata = jpeg_metadata(data.as_ref())?;
        Ok(Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || {
                let mut repr = decode_jpeg(data)?;
                if let Repr::Jpeg(image) = &mut repr {
                    let raw = image.data.as_ref();
                    if raw.len() >= 1024 {
                        let encoded = deflate_encode(raw);
                        if encoded.len() + 32 < raw.len() {
                            image.data = encoded.into();
                            image.deflated = true;
                        }
                    }
                }
                Ok(repr)
            }),
            metadata,
            sip: hash,
            interpolate: false,
        })))
    }

    /// Create a new bitmap image from a `.jpg` file with custom ICC profile.
    #[doc(hidden)]
    pub fn from_jpeg_with_icc(
        data: Data,
        icc_profile: Option<Data>,
        interpolate: bool,
    ) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let mut metadata = jpeg_metadata(data.as_ref())?;
        let icc_profile =
            icc_profile.and_then(|d| get_icc_profile_type(d.as_ref(), metadata.color_space));
        metadata.icc = icc_profile;

        Ok(Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || decode_jpeg(data)),
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Create a new bitmap image from a `.gif` file.
    pub fn from_gif(data: Data, interpolate: bool) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let metadata = gif_metadata(data.as_ref())?;

        // Omit invalid images before registering any page resources.
        let inner = Deferred::new(move || decode_gif(data));
        if let Err(error) = inner.wait() {
            return Err(error.clone());
        }
        Ok(Self(Arc::new(ImageRepr {
            inner,
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Create a new bitmap image from a `.webp` file.
    ///
    /// Returns `None` if krilla was unable to parse the file.
    pub fn from_webp(data: Data, interpolate: bool) -> Result<Image, String> {
        let hash = data.as_ref().sip_hash();
        let metadata = webp_metadata(data.as_ref())?;

        // Omit invalid images before registering any page resources.
        let inner = Deferred::new(move || decode_webp(data));
        if let Err(error) = inner.wait() {
            return Err(error.clone());
        }
        Ok(Self(Arc::new(ImageRepr {
            inner,
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Create a new image from a custom image.
    ///
    /// Panics if the dimensions of the image and the length of the
    /// data doesn't match.
    pub fn from_custom<T: CustomImage>(image: T, interpolate: bool) -> Result<Image, String> {
        let hash = (image.clone(), interpolate).sip_hash();
        let metadata = ImageMetadata {
            size: image.size(),
            color_space: image.color_space(),
            has_alpha: image.alpha_channel().is_some(),
            bits_per_component: image.bits_per_component(),
            icc: image
                .icc_profile()
                .and_then(|d| get_icc_profile_type(d, image.color_space())),
        };

        Ok(Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || {
                let bytes_per_component = (image.bits_per_component().as_u8() / 8) as u32;
                let color_channel_len = bytes_per_component
                    * image.color_space().num_components() as u32
                    * metadata.size.0
                    * metadata.size.1;
                let color_channel = image.color_channel();
                assert_eq!(color_channel.len(), color_channel_len as usize);

                let alpha_channel_len = bytes_per_component * metadata.size.0 * metadata.size.1;
                let alpha_channel = image.alpha_channel();
                if let Some(alpha_channel) = alpha_channel {
                    assert_eq!(alpha_channel.len(), alpha_channel_len as usize);
                }

                Ok(Repr::Sampled(SampledRepr {
                    color_channel: deflate_encode(color_channel),
                    alpha_channel: image.alpha_channel().map(deflate_encode),
                    color_predictor: 0,
                    alpha_predictor: 0,
                    bits_per_component: image.bits_per_component(),
                }))
            }),
            metadata,
            sip: hash,
            interpolate,
        })))
    }

    /// Create a new RGB image from raw RGBA pixels.
    pub fn from_rgba8(data: Vec<u8>, width: u32, height: u32) -> Self {
        // Raw samples have no header. The same bytes in a different
        // rectangle must not alias a previously embedded XObject.
        let hash = (width, height, data.sip_hash()).sip_hash();
        let metadata = ImageMetadata {
            has_alpha: true,
            size: (width, height),
            bits_per_component: BitsPerComponent::Eight,
            color_space: ImageColorspace::Rgb,
            icc: None,
        };

        Self(Arc::new(ImageRepr {
            inner: Deferred::new(move || {
                let (color_channel, alpha_channel, bits_per_component) =
                    handle_u8_image(&data, ColorSpace::RGBA, width as usize);

                Ok(sampled(color_channel, alpha_channel, bits_per_component))
            }),
            metadata,
            sip: hash,
            interpolate: false,
        }))
    }

    /// Whether viewers should smooth the image when they enlarge it.
    pub fn interpolate(&self) -> bool { self.0.interpolate }

    /// Return the size of the image.
    pub fn size(&self) -> (u32, u32) {
        self.0.size()
    }

    fn icc(&self) -> Option<GenericICCProfile> {
        self.0.icc()
    }

    fn color_space(&self) -> ImageColorspace {
        self.0.color_space()
    }

    pub(crate) fn serialize(
        self,
        sc: &mut SerializeContext,
        root_ref: Ref,
    ) -> Deferred<KrillaResult<Chunk>> {
        self.serialize_image(sc, root_ref, None)
    }

    pub(crate) fn serialize_gradient(
        self,
        sc: &mut SerializeContext,
        root_ref: Ref,
    ) -> Deferred<KrillaResult<Chunk>> {
        let mask = if let Ok(Repr::Sampled(samples)) = self.0.inner.wait() {
            samples
                .alpha_channel
                .as_ref()
                .map(|bytes| sc.gradient_mask(self.size(), bytes))
        } else {
            None
        };
        self.serialize_image(sc, root_ref, mask)
    }

    fn serialize_image(
        self,
        sc: &mut SerializeContext,
        root_ref: Ref,
        gradient_mask: Option<(Ref, bool)>,
    ) -> Deferred<KrillaResult<Chunk>> {
        let soft_mask_id = self.0.metadata.has_alpha.then(|| {
            sc.register_validation_error(ValidationError::Transparency(sc.location));
            gradient_mask.unwrap_or_else(|| (sc.new_ref(), true))
        });

        let icc_ref = self.icc().and_then(|ic| {
            if sc
                .serialize_settings()
                .pdf_version()
                .supports_icc(ic.metadata())
                && self.color_space().matches_icc_profile(&ic)
            {
                let ref_ = match ic {
                    GenericICCProfile::Luma(l) => sc.register_cacheable(ICCBasedColorSpace(l)),
                    GenericICCProfile::Rgb(r) => sc.register_cacheable(ICCBasedColorSpace(r)),
                    GenericICCProfile::Cmyk(c) => sc.register_cacheable(ICCBasedColorSpace(c)),
                };

                Some(ref_)
            } else {
                // Don't embed ICC profiles from images if the current
                // PDF version does not support it.
                None
            }
        });

        if self.0.interpolate {
            sc.register_validation_error(ValidationError::ImageInterpolation(sc.location));
        }

        let serialize_settings = sc.serialize_settings().clone();

        let cs = {
            let cs = match self.color_space() {
                ImageColorspace::Rgb => {
                    rgb::color_space(sc.serialize_settings().no_device_cs).into()
                }
                ImageColorspace::Luma => {
                    luma::color_space(sc.serialize_settings().no_device_cs).into()
                }
                ImageColorspace::Cmyk => match cmyk::color_space(&sc.serialize_settings()) {
                    None => {
                        sc.register_validation_error(ValidationError::MissingCMYKProfile);
                        crate::color::DeviceColorSpace::Cmyk.into()
                    }
                    Some(cs) => cs.into(),
                },
            };

            sc.register_colorspace(cs)
        };

        let supports_bit_depth = sc
            .serialize_settings()
            .configuration
            .version()
            .supports_bit_depth(self.0.metadata.bits_per_component);
        let location = sc.location;

        Deferred::new(move || {
            if !supports_bit_depth {
                return Err(KrillaError::SixteenBitImage(self.clone(), location));
            }

            let repr = self
                .0
                .inner
                .wait()
                .as_ref()
                .map_err(|e| KrillaError::Image(self.clone(), location, e.clone()))?;

            // The encoded payloads are already available. Reserve room for
            // both streams before writing the first dictionary. A shared
            // gradient mask is emitted only by its owner.
            let payload = match repr {
                Repr::Jpeg(jpeg) => jpeg.data.as_ref().len(),
                Repr::Sampled(sampled) => {
                    let mask = sampled.alpha_channel.as_ref()
                        .filter(|_| matches!(soft_mask_id, Some((_, true))))
                        .map_or(0, Vec::len);
                    sampled.color_channel.len() + mask
                }
            };
            let mut chunk = Chunk::with_capacity(payload + 1024);

            let alpha_mask = match repr {
                Repr::Sampled(sampled) => sampled.alpha_channel.as_ref().map(|mask_data| {
                    let (soft_mask_id, write_mask) = soft_mask_id.unwrap();
                    if !write_mask {
                        return soft_mask_id;
                    }
                    let mask_stream = FilterStreamBuilder::new_from_deflated(mask_data)
                        .finish(&serialize_settings);
                    let mut s_mask = chunk.image_xobject(soft_mask_id, mask_stream.encoded_data());
                    mask_stream.write_filters(s_mask.deref_mut().deref_mut());
                    s_mask.width(self.size().0 as i32);
                    s_mask.height(self.size().1 as i32);
                    s_mask.pair(
                        Name(b"ColorSpace"),
                        // Mask color space must be device gray -- see Table 145.
                        DEVICE_GRAY.to_pdf_name(),
                    );

                    if self.0.interpolate {
                        s_mask.interpolate(true);
                    }

                    write_predictor(s_mask.deref_mut(), sampled.alpha_predictor, self.size().0, serialize_settings.ascii_compatible);
                    s_mask.bits_per_component(repr.bits_per_component().as_u8() as i32);
                    soft_mask_id
                }),
                Repr::Jpeg(_) => None,
            };

            let filter_stream = match repr {
                Repr::Sampled(s) => FilterStreamBuilder::new_from_deflated(&s.color_channel)
                    .finish(&serialize_settings),
                Repr::Jpeg(j) => FilterStreamBuilder::new_from_jpeg_data(j.data.as_ref(), j.deflated)
                    .finish(&serialize_settings),
            };

            let mut image_x_object = chunk.image_xobject(root_ref, filter_stream.encoded_data());
            filter_stream.write_filters(image_x_object.deref_mut().deref_mut());
            image_x_object.width(self.size().0 as i32);
            image_x_object.height(self.size().1 as i32);

            if let Some(icc_ref) = icc_ref {
                image_x_object.pair(Name(b"ColorSpace"), icc_ref);
            } else {
                set_colorspace(cs, image_x_object.deref_mut());
            }

            if self.0.interpolate {
                image_x_object.interpolate(true);
            }

            // Photoshop CMYK images need to be inverted, see
            // https://github.com/sile-typesetter/libtexpdf/blob/1891bee5e0b73165e4a259f910d3ea3fe1df0b42/jpegimage.c#L25-L51
            // I'm not sure if this applies to all JPEG CMYK images out there, but for now we just
            // always do it. In libtexpdf, they only seem to do it if they can find the Adobe APP
            // marker.
            if let Repr::Jpeg(j) = repr {
                if j.invert_cmyk {
                    image_x_object
                        .decode([1.0, 0.0].repeat(self.color_space().num_components() as usize));
                }
            }

            if let Repr::Sampled(s) = repr {
                write_predictor(image_x_object.deref_mut(), s.color_predictor, self.size().0, serialize_settings.ascii_compatible);
            }
            image_x_object.bits_per_component(repr.bits_per_component().as_u8() as i32);
            if let Some(soft_mask_id) = alpha_mask {
                image_x_object.s_mask(soft_mask_id);
            }
            image_x_object.finish();

            Ok(chunk)
        })
    }
}

/// Plain eight bit samples of a picture, top row first.
pub struct Samples {
    /// Red, green and blue for every pixel.
    pub rgb: Vec<u8>,
    /// Opacity for every pixel, unless all are opaque.
    pub alpha: Option<Vec<u8>>,
    /// The ICC profile of the colors, unless they are sRGB.
    pub profile: Option<Vec<u8>>,
}

impl Image {
    /// Unpack the samples that a PDF would embed.
    pub fn samples(&self) -> Result<Samples, String> {
        let (w, h) = (self.size().0 as usize, self.size().1 as usize);
        let channels = usize::from(self.color_space().num_components());
        let (colors, alpha) = match self.0.inner.wait().as_ref().map_err(Clone::clone)? {
            Repr::Sampled(s) => {
                let depth = usize::from(s.bits_per_component.as_u8() / 8);
                (
                    unpack(&s.color_channel, s.color_predictor, w * channels, h, depth)?,
                    s.alpha_channel.as_ref().map(|a| unpack(a, s.alpha_predictor, w, h, depth)).transpose()?,
                )
            }
            Repr::Jpeg(j) => {
                let plain;
                let data = if j.deflated { plain = inflate(j.data.as_ref())?; &plain } else { j.data.as_ref() };
                (JpegDecoder::new(Cursor::new(data)).decode().map_err(|e| e.to_string())?, None)
            }
        };
        let rgb = if colors.len() == w * h { colors.iter().flat_map(|&v| [v; 3]).collect() } else { colors };
        // CMYK photos were already converted by the JPEG decoder.
        if rgb.len() != w * h * 3 { return Err("unsupported picture".into()) }
        let profile = self.icc().filter(|icc| self.color_space().matches_icc_profile(icc)).map(|icc| icc.bytes());
        Ok(Samples { rgb, alpha, profile: profile.transpose()? })
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut plain = Vec::new();
    flate2::read::ZlibDecoder::new(data).read_to_end(&mut plain).map_err(|e| e.to_string())?;
    Ok(plain)
}

/// Undo `encode_samples`. Of two byte samples only the high byte stays.
fn unpack(data: &[u8], predictor: u8, samples: usize, height: usize, depth: usize) -> Result<Vec<u8>, String> {
    let (row, left) = (samples * depth, usize::from(predictor));
    let mut out = vec![0; (row + usize::from(predictor != 0)) * height];
    let len = libdeflater::Decompressor::new().zlib_decompress(data, &mut out).map_err(|e| format!("{e:?}"))?;
    if len != out.len() { return Err("short picture".into()) }
    if predictor != 0 {
        let mut plain: Vec<u8> = Vec::with_capacity(row * height);
        for line in out.chunks_exact(row + 1) {
            let from = plain.len();
            for (x, &v) in line[1..].iter().enumerate() {
                let before = match line[0] {
                    0 => 0,
                    1 if x < left => 0,
                    1 => plain[from + x - left],
                    2 if from == 0 => 0,
                    2 => plain[from + x - row],
                    _ => return Err("unknown row filter".into()),
                };
                plain.push(v.wrapping_add(before));
            }
        }
        out = plain;
    }
    Ok(if depth == 2 { out.into_iter().step_by(2).collect() } else { out })
}

const PNG_TRANSFORMATIONS: Transformations = Transformations::EXPAND;

fn png_metadata(data: &[u8]) -> Result<ImageMetadata, String> {
    let cursor = Cursor::new(data);
    let mut decoder = png::Decoder::new(cursor);
    decoder.set_transformations(PNG_TRANSFORMATIONS);
    let reader = decoder
        .read_info()
        .map_err(|e| e.to_string().to_ascii_lowercase())?;
    let info = reader.info();

    let size = (info.width, info.height);
    let (color_type, bit_depth) = reader.output_color_type();
    let bits_per_component = match bit_depth {
        // We will normalize to 8 when decoding.
        BitDepth::One | BitDepth::Two | BitDepth::Four | BitDepth::Eight => BitsPerComponent::Eight,
        BitDepth::Sixteen => BitsPerComponent::Sixteen,
    };

    let (image_color_space, has_alpha) = match color_type {
        ColorType::Grayscale => (ImageColorspace::Luma, false),
        ColorType::GrayscaleAlpha => (ImageColorspace::Luma, true),
        ColorType::Rgb => (ImageColorspace::Rgb, false),
        ColorType::Rgba => (ImageColorspace::Rgb, true),
        ColorType::Indexed => {
            return Err("image uses an indexed color space, which is unsupported".to_string())
        }
    };
    let icc = info
        .icc_profile
        .as_ref()
        .and_then(|i| get_icc_profile_type(i, image_color_space));
    // A PNG sRGB chunk declares the color space even if the encoder also
    // wrote gAMA or cHRM for older decoders. Prefer the embedded ICC profile
    // and keep the existing untagged alpha-image fallback.
    #[cfg(feature = "chrome-print")]
    let icc = icc.or_else(|| {
        let untagged_alpha = has_alpha && info.gama_chunk.is_none() && info.chrm_chunk.is_none();
        if matches!(image_color_space, ImageColorspace::Rgb)
            && info.icc_profile.is_none()
            && (info.srgb.is_some() || untagged_alpha)
        {
            static SRGB: std::sync::OnceLock<ICCProfile<3>> = std::sync::OnceLock::new();
            Some(GenericICCProfile::Rgb(SRGB.get_or_init(||
                ICCProfile::new(include_bytes!("../../icc/sRGB-v2-magic.icc")).unwrap()).clone()))
        } else { None }
    });

    Ok(ImageMetadata {
        has_alpha,
        size,
        bits_per_component,
        color_space: image_color_space,
        icc,
    })
}

// PDF viewers can downsample an image's RGB and soft mask separately.
// Split print RGBA directly into the two PDF planes. Preserve the
// original alpha for neighbour selection and only dilate into RGB.
// The caller verifies non-zero dimensions and the bounded buffer size.
fn print_planes(
    reader: &mut png::Reader<Cursor<&[u8]>>,
    frame: Option<&[u8]>,
    width: usize,
    height: usize,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let stride = width.div_ceil(64);
    let mut coverage = vec![0u64; height * stride];
    let mut rgb = vec![0; width*height*3];
    let mut alpha = vec![0; width*height];
    // Reuse the decoder's row scratch instead of materializing the entire
    // RGBA image. Only final planes and immutable coverage survive each row.
    for (y, ((color, mask), flags)) in rgb.chunks_exact_mut(width * 3)
        .zip(alpha.chunks_exact_mut(width))
        .zip(coverage.chunks_exact_mut(stride)).enumerate()
    {
        let row;
        let source = if let Some(pixels) = frame {
            &pixels[y * width * 4..(y + 1) * width * 4]
        } else {
            row = reader.next_row().map_err(|e| e.to_string())?
                .ok_or_else(|| "missing PNG row".to_string())?;
            row.data()
        };
        if source.len() != width * 4 {
            return Err("unexpected PNG row size".into());
        }
        for (((chunk, dst), a8), bits) in source.chunks(256)
            .zip(color.chunks_mut(192)).zip(mask.chunks_mut(64)).zip(flags)
        {
            // Reduce this tile's alpha bytes. A transparent tile already
            // has the correct zero-filled planes, including hidden RGB.
            let (mut any,mut all) = (0u8,255u8);
            for p in chunk.chunks_exact(4) {
                any |= p[3];
                all &= p[3];
            }
            if any == 0 { continue; }
            if all == 255 {
                *bits = u64::MAX >> (64 - a8.len());
                a8.fill(255);
                for (px,r) in chunk.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
                    r.copy_from_slice(&px[..3]);
                }
                continue;
            }
            let mut occupied = 0u64;
            for (x, ((px,r), byte)) in chunk.chunks_exact(4).zip(dst.chunks_exact_mut(3))
                .zip(a8).enumerate()
            {
                let a = px[3] as u32;
                *byte = px[3];
                if a == 0 { continue; }
                occupied |= 1u64 << x;
                if a == 255 { r.copy_from_slice(&px[..3]); continue; }
                // Preserve Skia's exact sequence, including half ties.
                const UNIT: f32 = 1.0 / 255.0;
                let reciprocal = 1.0 / (a as f32 * UNIT);
                for (c, src) in r.iter_mut().zip(px) {
                    let premul = (*src as u32 * a + 127) / 255;
                    *c = ((premul as f32 * UNIT) * reciprocal * 255.0).round_ties_even() as u8;
                }
            }
            *bits = occupied;
        }
    }
    // As in next_frame(), flush the remaining IDAT data and surface errors.
    if frame.is_none() && reader.next_row().map_err(|e| e.to_string())?.is_some() {
        return Err("unexpected extra PNG row".into());
    }
    for y in 0..height {
        let vertical = |col| {
            let mut bits = coverage[y * stride + col];
            if y > 0 { bits |= coverage[(y-1)*stride+col]; }
            if y+1 < height { bits |= coverage[(y+1)*stride+col]; }
            bits
        };
        for col in 0..stride {
            let current = coverage[y * stride + col];
            if current == u64::MAX { continue; }
            let row = vertical(col);
            let mut near = row | (row << 1) | (row >> 1);
            if col > 0 { near |= vertical(col-1) >> 63; }
            if col+1 < stride { near |= vertical(col+1) << 63; }
            let mut pending = near & !current;
            while pending != 0 {
                let x = col*64 + pending.trailing_zeros() as usize;
                if x >= width { break; }
                pending &= pending - 1;
                let pos = (y * width + x) * 3;
                let mut sum = [0u16; 3];
                let mut count = 0;
                for ny in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                    for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                        let i = ny * width + nx;
                        if alpha[i] > 0 {
                            count += 1;
                            for ch in 0..3 {
                                sum[ch] += rgb[i * 3 + ch] as u16;
                            }
                        }
                    }
                }
                for ch in 0..3 {
                    rgb[pos + ch] = (sum[ch] / count.max(1)) as u8;
                }
            }
        }
    }
    Ok((rgb, alpha))
}

fn decode_png(data: &[u8]) -> Result<Repr, String> {
    let cursor = Cursor::new(data);
    let mut decoder = png::Decoder::new(cursor);
    decoder.set_transformations(PNG_TRANSFORMATIONS);
    let mut reader = decoder
        .read_info()
        .map_err(|e| e.to_string().to_ascii_lowercase())?;
    let (color_type, bit_depth) = reader.output_color_type();
    let info = reader.info();
    let size = reader.output_buffer_size();
    if matches!((color_type, bit_depth), (ColorType::Rgba, BitDepth::Eight))
        && size <= 12 * 1024 * 1024 && info.animation_control.is_none()
    {
        let (w, h) = (info.width as usize, info.height as usize);
        if w != 0 && h != 0 && w.checked_mul(h).and_then(|n| n.checked_mul(4)) == Some(size) {
            let (colors, mask) = if info.interlaced {
                // Adam7 produces partial rows. Keep the existing complete-frame path.
                let mut pixels = vec![0; size];
                reader.next_frame(&mut pixels).map_err(|e| e.to_string())?;
                print_planes(&mut reader, Some(&pixels), w, h)?
            } else {
                print_planes(&mut reader, None, w, h)?
            };
            drop(reader);
            let (color_channel, color_predictor) = encode_samples(&colors, w, 3);
            drop(colors);
            let alpha = mask.iter().any(|&a| a != 255).then(|| encode_samples(&mask, w, 1));
            return Ok(Repr::Sampled(SampledRepr {
                color_channel, color_predictor,
                alpha_predictor: alpha.as_ref().map_or(0, |a| a.1),
                alpha_channel: alpha.map(|a| a.0),
                bits_per_component: BitsPerComponent::Eight,
            }));
        }
    }
    // Large RGBA images use raw samples (no print-plane dilation).
    // Decode into the final two planes with one borrowed scanline instead
    // of also holding a full interleaved frame. Preserve the exact zlib
    // members. Adam7 and animation require the frame-aware decoder.
    if matches!((color_type, bit_depth), (ColorType::Rgba, BitDepth::Eight))
        && !info.interlaced && info.animation_control.is_none()
    {
        let w = info.width as usize;
        let h = info.height as usize;
        let pixels = w.checked_mul(h).filter(|&n| n > 0 && n.checked_mul(4) == Some(size))
            .ok_or_else(|| "invalid PNG dimensions".to_string())?;
        let mut rgb = vec![0; pixels * 3];
        let mut mask = vec![0; pixels];
        for (color, alpha) in rgb.chunks_exact_mut(w * 3).zip(mask.chunks_exact_mut(w)) {
            let row = reader.next_row().map_err(|e| e.to_string())?
                .ok_or_else(|| "missing PNG row".to_string())?;
            if row.data().len() != w * 4 { return Err("unexpected PNG row size".into()); }
            for ((src, dst), a) in row.data().chunks_exact(4).zip(color.chunks_exact_mut(3)).zip(alpha) {
                dst.copy_from_slice(&src[..3]);
                *a = src[3];
            }
        }
        // The extra read completes IDAT validation, just like next_frame.
        if reader.next_row().map_err(|e| e.to_string())?.is_some() {
            return Err("unexpected extra PNG row".into());
        }
        drop(reader);
        let (color_channel, color_predictor) = encode_samples(&rgb, w, 3);
        drop(rgb);
        let alpha = mask.iter().any(|&a| a != 255).then(|| encode_samples(&mask, w, 1));
        return Ok(Repr::Sampled(SampledRepr {
            color_channel, color_predictor,
            alpha_predictor: alpha.as_ref().map_or(0, |a| a.1),
            alpha_channel: alpha.map(|a| a.0),
            bits_per_component: BitsPerComponent::Eight,
        }));
    }
    let width = info.width as usize;
    let mut img_data = vec![0; size];
    reader.next_frame(&mut img_data).map_err(|e| e.to_string())?;
    let (color_type, bit_depth) = reader.output_color_type();
    let color_space = match color_type {
        ColorType::Rgb => ColorSpace::RGB,
        ColorType::Rgba => ColorSpace::RGBA,
        ColorType::Grayscale => ColorSpace::Luma,
        ColorType::GrayscaleAlpha => ColorSpace::LumaA,
        _ => unreachable!(),
    };

    let (color_channel, alpha_channel, bits_per_component) = match bit_depth {
        BitDepth::Eight => handle_u8_image(&img_data, color_space, width),
        BitDepth::Sixteen => {
            let (c, a, b) = handle_u16_image(&img_data, color_space);
            ((c, 0), a.map(|a| (a, 0)), b)
        }
        _ => return Err("image has an unsupported bit-depth".to_string()),
    };

    Ok(sampled(color_channel, alpha_channel, bits_per_component))
}

fn jpeg_metadata(data: &[u8]) -> Result<ImageMetadata, String> {
    let reader = Cursor::new(data);
    let mut decoder = JpegDecoder::new(reader);
    decoder
        .decode_headers()
        .map_err(|e| e.to_string().to_ascii_lowercase())?;

    let size = {
        let dimensions = decoder
            .dimensions()
            .ok_or("failed to read image dimensions".to_string())?;
        (dimensions.0 as u32, dimensions.1 as u32)
    };

    let image_color_space = decoder
        .input_colorspace()
        .and_then(|c| c.try_into().ok())
        .ok_or("failed to read image colorspace".to_string())?;

    let icc = decoder
        .icc_profile()
        .and_then(|d| get_icc_profile_type(&d, image_color_space));

    Ok(ImageMetadata {
        has_alpha: false,
        size,
        bits_per_component: BitsPerComponent::Eight,
        color_space: image_color_space,
        icc,
    })
}

fn decode_jpeg(data: Data) -> Result<Repr, String> {
    let reader = Cursor::new(data.as_ref());
    let mut decoder = JpegDecoder::new(reader);
    decoder
        .decode_headers()
        .map_err(|e| e.to_string().to_ascii_lowercase())?;

    let input_color_space = decoder
        .input_colorspace()
        .ok_or("failed to read image colorspace".to_string())?;

    if matches!(
        input_color_space,
        ColorSpace::Luma
            | ColorSpace::YCbCr
            | ColorSpace::RGB
            | ColorSpace::CMYK
            | ColorSpace::YCCK
    ) {
        Ok(Repr::Jpeg(JpegRepr {
            data,
            deflated: false,
            bits_per_component: BitsPerComponent::Eight,
            invert_cmyk: matches!(input_color_space, ColorSpace::YCCK | ColorSpace::CMYK),
        }))
    } else {
        // JPEGs shouldn't be able to have a different color space?
        Err("image has an unknown color space".to_string())
    }
}

fn decode_gif(data: Data) -> Result<Repr, String> {
    let mut decoder = gif::DecodeOptions::new();
    decoder.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = decoder
        .read_info(data.as_ref())
        .map_err(|e| e.to_string().to_ascii_lowercase())?;
    let first_frame = decoder
        .read_next_frame()
        .map_err(|e| e.to_string())?
        .ok_or("GIF image seems to be empty".to_string())?;

    let (color_channel, alpha_channel, bits_per_component) =
        handle_u8_image(first_frame.buffer.as_ref(), ColorSpace::RGBA, first_frame.width as usize);

    Ok(sampled(color_channel, alpha_channel, bits_per_component))
}

fn gif_metadata(data: &[u8]) -> Result<ImageMetadata, String> {
    let size = imagesize::blob_size(data).map_err(|e| e.to_string().to_ascii_lowercase())?;

    Ok(ImageMetadata {
        // We always decode GIFs using RGBA, see `decode_gif`
        has_alpha: true,
        bits_per_component: BitsPerComponent::Eight,
        size: (size.width as u32, size.height as u32),
        color_space: ImageColorspace::Rgb,
        icc: None,
    })
}

fn webp_metadata(data: &[u8]) -> Result<ImageMetadata, String> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(data))
        .map_err(|e| e.to_string().to_ascii_lowercase())?;
    // Reject oversized first frames before allocating the pixel buffer.
    if decoder.output_buffer_size().is_none_or(|n| n > 64 * 1024 * 1024) {
        return Err("WebP frame exceeds 64 MiB".into());
    }
    decoder.set_memory_limit(64 * 1024 * 1024);
    let size = decoder.dimensions();
    let color_space = ImageColorspace::Rgb;
    let icc = decoder
        .icc_profile()
        .map_err(|e| e.to_string().to_ascii_lowercase())?
        .and_then(|d| get_icc_profile_type(&d, color_space));

    Ok(ImageMetadata {
        has_alpha: decoder.has_alpha(),
        bits_per_component: BitsPerComponent::Eight,
        size,
        color_space,
        icc,
    })
}

fn decode_webp(data: Data) -> Result<Repr, String> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(data.as_ref()))
        .map_err(|e| e.to_string().to_ascii_lowercase())?;
    let mut first_frame = vec![0; decoder.output_buffer_size().ok_or("image is too large")?];
    decoder
        .read_image(&mut first_frame)
        .map_err(|e| e.to_string().to_ascii_lowercase())?;

    let color_space = if decoder.has_alpha() {
        ColorSpace::RGBA
    } else {
        ColorSpace::RGB
    };

    let (color_channel, alpha_channel, bits_per_component) =
        handle_u8_image(&first_frame, color_space, decoder.dimensions().0 as usize);

    Ok(sampled(color_channel, alpha_channel, bits_per_component))
}

fn handle_u8_image(data: &[u8], cs: ColorSpace, width: usize) -> ((Vec<u8>, u8), Option<(Vec<u8>, u8)>, BitsPerComponent) {
    let mut alphas = if cs.has_alpha() {
        Vec::with_capacity(data.len() / cs.num_components())
    } else {
        Vec::new()
    };

    let color_channel = match cs {
        ColorSpace::RGB => encode_samples(data, width, 3),
        ColorSpace::RGBA => {
            let mut buf = vec![0; data.len() / 4 * 3];
            alphas.resize(data.len() / 4, 0);
            for ((src, rgb), alpha) in data.chunks_exact(4).zip(buf.chunks_exact_mut(3)).zip(&mut alphas) {
                rgb.copy_from_slice(&src[..3]);
                *alpha = src[3];
            }
            encode_samples(&buf, width, 3)
        }
        ColorSpace::Luma => encode_samples(data, width, 1),
        ColorSpace::LumaA => {
            let mut buf = Vec::with_capacity(data.len() / 2);
            data.chunks_exact(2).for_each(|data| {
                buf.push(data[0]);
                alphas.push(data[1]);
            });
            encode_samples(&buf, width, 1)
        }
        // PNG/WEBP/GIF only support those three, so should be enough?
        _ => unimplemented!(),
    };

    let alpha_channel = if !alphas.is_empty() && alphas.iter().any(|v| *v != 255) {
        Some(encode_samples(&alphas, width, 1))
    } else {
        None
    };

    (color_channel, alpha_channel, BitsPerComponent::Eight)
}

fn handle_u16_image(data: &[u8], cs: ColorSpace) -> (Vec<u8>, Option<Vec<u8>>, BitsPerComponent) {
    let mut alphas = if cs.has_alpha() {
        Vec::with_capacity(data.len() / cs.num_components())
    } else {
        Vec::new()
    };

    let encoded_image = match cs {
        ColorSpace::RGB => deflate_encode(data),
        ColorSpace::RGBA => {
            let mut buf = Vec::with_capacity(data.len() * 3 / 4);
            data.chunks_exact(8).for_each(|data| {
                buf.extend_from_slice(&data[0..6]);
                alphas.extend_from_slice(&data[6..]);
            });
            deflate_encode(&buf)
        }
        ColorSpace::Luma => deflate_encode(data),
        ColorSpace::LumaA => {
            let mut buf = Vec::with_capacity(data.len() / 2);
            data.chunks_exact(4).for_each(|data| {
                buf.extend_from_slice(&data[0..2]);
                alphas.extend_from_slice(&data[2..]);
            });
            deflate_encode(&buf)
        }
        // PNG/WEBP/GIF only support those three, so should be enough?
        _ => unimplemented!(),
    };

    let encoded_mask = if !alphas.is_empty() {
        Some(deflate_encode(&alphas))
    } else {
        None
    };

    (encoded_image, encoded_mask, BitsPerComponent::Sixteen)
}

fn get_icc_profile_type(data: &[u8], color_space: ImageColorspace) -> Option<GenericICCProfile> {
    let wrapper = match color_space {
        ImageColorspace::Rgb => GenericICCProfile::Rgb(ICCProfile::new(data)?),
        ImageColorspace::Luma => GenericICCProfile::Luma(ICCProfile::new(data)?),
        ImageColorspace::Cmyk => GenericICCProfile::Cmyk(ICCProfile::new(data)?),
    };

    Some(wrapper)
}

#[cfg(test)]
mod tests {
    use crate::image::Image;
    use std::sync::Arc;

    #[test]
    fn invalid_png_image() {
        let e = Image::from_png(Arc::new(b"dfngiudfg".to_vec()).into(), false);
        assert!(e.is_err());
    }

    #[test]
    fn invalid_jpeg_image() {
        let e = Image::from_jpeg(Arc::new(b"dfngiudfg".to_vec()).into(), false);
        assert!(e.is_err());
    }
}

#[path = "gradient_image.rs"]
mod gradient_image;
pub use gradient_image::GradientBand;
pub(crate) use gradient_image::Sheet;

// Sample evenly across the plane before allocating a filtered copy. Low
// diversity (e.g. barcodes) and white space compress well as raw runs.
// Pick the dominant direction on this plane, then deflate exactly once.
fn encode_samples(data: &[u8], width: usize, bpp: usize) -> (Vec<u8>, u8) {
    let stride = width.saturating_mul(bpp);
    if !cfg!(feature = "chrome-print") || stride == 0 || stride >= data.len()
        || data.len() < 2048 || data.len() % stride != 0
    {
        return (deflate_encode(data), 0);
    }
    let mut seen = [false; 256];
    let mut levels = 0;
    let mut horizontal = 0;
    let mut vertical = 0;
    let step = ((data.len() - stride) / 2048).max(1);
    let mut samples = 0;
    let mut unchanged = 0;
    for i in (stride..data.len()).step_by(step) {
        let v = data[i];
        if !seen[v as usize] {
            seen[v as usize] = true;
            levels += 1;
        }
        unchanged += usize::from(v == data[i-bpp]);
        horizontal += (v.wrapping_sub(data[i-bpp]) as i8).unsigned_abs() as usize;
        vertical += (v.wrapping_sub(data[i-stride]) as i8).unsigned_abs() as usize;
        samples += 1;
    }
    // Preserve repetitive artwork and already smooth ramps: extra row
    // bytes can disrupt long identical sequences in the original stream.
    if levels < 32 || unchanged * 5 >= samples * 4 || horizontal.max(vertical) < samples
        || horizontal.min(vertical) > samples * 40
    {
        return (deflate_encode(data), 0);
    }
    let mut filtered = Vec::with_capacity(data.len() + data.len() / stride);
    let up = vertical < horizontal;
    for (y, row) in data.chunks_exact(stride).enumerate() {
        if up && y == 0 {
            filtered.push(0);
            filtered.extend_from_slice(row);
            continue;
        }
        filtered.push(if up { 2 } else { 1 });
        let (start, prior) = if up {
            (0, &data[(y-1)*stride..y*stride])
        } else {
            filtered.extend_from_slice(&row[..bpp]);
            (bpp, row)
        };
        filtered.extend(row[start..].iter().zip(prior).map(|(&v, &p)| v.wrapping_sub(p)));
    }
    (deflate_encode(&filtered), bpp as u8)
}

fn write_predictor(stream: &mut pdf_writer::Stream<'_>, bpp: u8, width: u32, ascii: bool) {
    if bpp == 0 { return; }
    let set = |mut params: pdf_writer::writers::DecodeParms<'_>| {
        params.predictor(pdf_writer::types::Predictor::PngOptimum)
            .colors(bpp as i32).bits_per_component(8).columns(width as i32);
    };
    if ascii {
        // FilterStreamBuilder adds ASCIIHex outside Flate. DecodeParms
        // must follow the same order as the decoding filters.
        let mut params = stream.insert(Name(b"DecodeParms")).array();
        params.item(pdf_writer::Null);
        set(params.push().start());
    } else {
        set(stream.decode_parms());
    }
}
