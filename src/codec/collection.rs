use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use whereat::{At, ResultAtExt};
use zencodec::{
    ImageFormat, ResourceLimits, SharedPulse,
    collection::{
        Cause, Collection, CollectionError, CollectionFactory, CollectionOpenContext,
        CollectionOpenError, Composition, ErasedCollection, ImageDescription, ImageId,
        ImageRequest, Origin, RegionRequest, SelectionError,
    },
    decode::DecodePolicy,
    image::{ImageGeometry, ImageInterpretation, ImageOutput},
    source::DynReadAt,
};
use zenpixels::{Orientation, PixelBuf, PixelFormat, PixelRect};

use super::{
    Cicp, ImageInfo, color_origin, compose_orientation, decoded_spec, hdr_metadata, nclx_to_cicp,
    state_widened_depth, with_item_hdr,
};
use crate::{
    DecoderConfig, HeicError, Limits,
    error::{at_core, check_stop},
    heif::{self, FourCC, HeifContainer, Item, ItemType},
};

const MAX_ITEMS: usize = 4096;
const MAX_EDGES: usize = 16384;

/// Register this factory with [`zencodec::CodecSet::with_collection`] to open
/// resident HEIF item collections. Primary images precede other visible items.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct HeicCollectionFactory {
    decoder: DecoderConfig,
}

impl HeicCollectionFactory {
    /// Use this configuration's ordered HEVC backend selection.
    pub fn new(decoder: DecoderConfig) -> Self {
        Self { decoder }
    }
}

impl CollectionFactory for HeicCollectionFactory {
    fn formats(&self) -> &[ImageFormat] {
        &[ImageFormat::Heic]
    }

    fn open_with<'a>(
        &self,
        source: &'a mut dyn DynReadAt,
        context: CollectionOpenContext,
    ) -> Result<ErasedCollection<'a>, Cause> {
        if context.view != Composition::Composited {
            return Err(SelectionError::UnsupportedComposition.into());
        }
        if context.output_storage.is_some() {
            return Err(CollectionOpenError::UnsupportedOutputStorage.into());
        }
        if let Some(policy) = context
            .policy
            .filter(|policy| *policy != DecodePolicy::none())
        {
            return Err(CollectionOpenError::UnsupportedDecodePolicy {
                unsupported: policy,
            }
            .into());
        }
        let limits = context.limits.unwrap_or_default();
        let mut unsupported = limits;
        unsupported.max_pixels = None;
        unsupported.max_width = None;
        unsupported.max_height = None;
        unsupported.max_memory_bytes = None;
        unsupported.max_input_bytes = None;
        unsupported.max_output_bytes = None;
        if unsupported != ResourceLimits::default() {
            return Err(CollectionOpenError::UnsupportedLimits { unsupported }.into());
        }
        let pulse = context.pulse;
        check_stop(&pulse)?;
        let data = DynReadAt::as_slice(source).ok_or(CollectionOpenError::ResidentInputRequired)?;
        limits
            .check_input_size(data.len() as u64)
            .map_err(At::wrap)?;
        let defaults = Limits::default();
        let native_limits = Limits {
            max_pixels: limits.max_pixels.or(defaults.max_pixels),
            max_width: limits.max_width.map(u64::from).or(defaults.max_width),
            max_height: limits.max_height.map(u64::from).or(defaults.max_height),
            max_memory_bytes: limits.max_memory_bytes.or(defaults.max_memory_bytes),
            ..defaults
        };
        let container = heif::parse(data, &pulse)?;
        let (roots, children) = items(&container, &pulse)?;
        check_stop(&pulse)?;
        Ok(ErasedCollection::new(HeicItems {
            container,
            roots,
            children,
            pulse,
            origin: Origin::new(),
            limits: native_limits,
            decoder: self.decoder.clone(),
        }))
    }
}

type Children = BTreeMap<u32, Vec<u32>>;

fn items(
    container: &HeifContainer<'_>,
    pulse: &SharedPulse,
) -> Result<(Vec<u32>, Children), Cause> {
    if container.item_infos.len() > MAX_ITEMS {
        return Err(SelectionError::DiscoveryLimit.into());
    }
    let is_image =
        |kind: ItemType| !matches!(kind, ItemType::Exif | ItemType::Mime | ItemType::Unknown(_));
    let mut incoming: BTreeMap<_, _> = container
        .item_infos
        .iter()
        .filter(|info| is_image(info.item_type.into()))
        .map(|info| (info.item_id, 0usize))
        .collect();
    let mut children = Children::new();
    let mut seen = BTreeSet::new();
    let mut total = 0usize;
    for reference in &container.item_references {
        check_stop(pulse)?;
        total = total.saturating_add(reference.to_item_ids.len());
        if total > MAX_EDGES {
            return Err(SelectionError::DiscoveryLimit.into());
        }
        for &to in &reference.to_item_ids {
            let from = reference.from_item_id;
            let (parent, child) = match reference.reference_type {
                FourCC::DIMG => (from, to),
                FourCC::THMB | FourCC::AUXL => (to, from),
                _ => break,
            };
            if incoming.contains_key(&parent)
                && let Some(degree) = incoming.get_mut(&child)
                && seen.insert((parent, child))
            {
                *degree += 1;
                children.entry(parent).or_default().push(child);
            }
        }
    }
    let mut roots = Vec::new();
    let primary = container.primary_item_id;
    if !incoming.contains_key(&primary) {
        return Err(At::wrap(HeicError::NoPrimaryImage).into());
    }
    roots.push(primary);
    roots.extend(
        container
            .item_infos
            .iter()
            .filter(|info| {
                !info.hidden && info.item_id != primary && incoming.get(&info.item_id) == Some(&0)
            })
            .map(|info| info.item_id),
    );
    let mut pending: Vec<_> = incoming
        .iter()
        .filter_map(|(&id, &degree)| (degree == 0).then_some(id))
        .collect();
    let mut visited = 0;
    while let Some(parent) = pending.pop() {
        check_stop(pulse)?;
        visited += 1;
        for child in children.get(&parent).into_iter().flatten() {
            let degree = incoming.get_mut(child).unwrap();
            *degree -= 1;
            if *degree == 0 {
                pending.push(*child);
            }
        }
    }
    if visited != incoming.len() {
        return Err(SelectionError::Cycle.into());
    }
    Ok((roots, children))
}

struct HeicItems<'a> {
    container: HeifContainer<'a>,
    roots: Vec<u32>,
    children: Children,
    pulse: SharedPulse,
    origin: Origin,
    limits: Limits,
    decoder: DecoderConfig,
}

type Selected<T> = Result<T, At<CollectionError>>;

impl HeicItems<'_> {
    fn check(&self) -> Selected<()> {
        check_stop(&self.pulse).map_err(located)
    }

    fn key(&self, image: &ImageId) -> Selected<u32> {
        self.check()?;
        self.origin
            .key(image)
            .map(|key| key as u32)
            .map_err(located)
    }

    fn item(&self, image: &ImageId) -> Selected<Item> {
        self.container
            .item_rendition(self.key(image)?)
            .ok_or_else(|| {
                located(At::wrap(HeicError::InvalidData(
                    "image rendition is missing",
                )))
            })
    }
}

impl Collection for HeicItems<'_> {
    type Cursor = alloc::vec::IntoIter<u32>;

    fn view(&self) -> Composition {
        Composition::Composited
    }

    fn images(&mut self) -> Selected<Self::Cursor> {
        self.check()?;
        Ok(self.roots.clone().into_iter())
    }

    fn children(&mut self, image: &ImageId) -> Selected<Self::Cursor> {
        Ok(self
            .children
            .get(&self.key(image)?)
            .cloned()
            .unwrap_or_default()
            .into_iter())
    }

    fn next(&mut self, cursor: &mut Self::Cursor) -> Selected<Option<ImageId>> {
        self.check()?;
        Ok(cursor.next().map(|key| self.origin.image(u64::from(key))))
    }

    fn describe(&mut self, image: &ImageId) -> Selected<ImageDescription> {
        let item = self.item(image)?;
        let size = item
            .dimensions
            .ok_or_else(|| located(SelectionError::UnsupportedDescription))?;
        if item
            .transforms
            .iter()
            .any(|transform| matches!(transform, heif::Transform::CleanAperture(_)))
        {
            return Err(located(SelectionError::UnsupportedDescription));
        }
        self.limits
            .check_dimensions(size.0, size.1)
            .map_err(located)?;
        let description =
            ImageDescription::new(size).with_orientation(compose_orientation(&item.transforms));
        description.validate()?;
        self.check()?;
        Ok(description)
    }

    fn decode(&mut self, image: &ImageId, request: &ImageRequest) -> Selected<ImageOutput> {
        let item = self.item(image)?;
        if !matches!(request.region, RegionRequest::Full) {
            if let Some((w, h)) = item.dimensions {
                request.region.resolve(w, h).map_err(located)?;
            }
            return Err(located(SelectionError::UnsupportedRegion));
        }
        let frame = crate::decode::decode_collection_item(
            &self.container,
            &item,
            self.decoder.backend_set(),
            &self.limits,
            &self.pulse,
            Some(1),
        )
        .map_err(located)?;
        let orientation = compose_orientation(&item.transforms);
        let (width, height) = (frame.cropped_width(), frame.cropped_height());
        let has_alpha = frame.alpha_plane.is_some();
        let bit_depth = frame.bit_depth;
        let alpha_depth = frame.alpha_bit_depth.unwrap_or(bit_depth);
        self.limits
            .check_dimensions(width, height)
            .map_err(located)?;
        let buffer = if bit_depth > 8 || alpha_depth > 8 {
            let (samples, spec) = if has_alpha {
                (frame.to_rgba16(), PixelFormat::RGBA16_SRGB)
            } else {
                (frame.to_rgb16(), PixelFormat::RGB16_SRGB)
            };
            PixelBuf::from_samples(
                samples.map_err(at_core).map_err(located)?,
                width,
                height,
                spec,
            )
            .map(|buf| state_widened_depth(buf, bit_depth, alpha_depth))
        } else {
            let (samples, spec) = if has_alpha {
                (frame.to_rgba(), PixelFormat::RGBA8_SRGB)
            } else {
                (frame.to_rgb(), PixelFormat::RGB8_SRGB)
            };
            PixelBuf::from_samples(
                samples.map_err(at_core).map_err(located)?,
                width,
                height,
                spec,
            )
        }
        .map_err_at(|_| HeicError::InvalidData("pixel buffer size mismatch"))
        .map_err(located)?;

        let cicp = self
            .container
            .rendition_nclx(&item)
            .and_then(nclx_to_cicp)
            .or_else(|| {
                Cicp::try_from_bytes([
                    frame.color_primaries,
                    frame.transfer_characteristics,
                    frame.matrix_coeffs,
                    u8::from(frame.full_range),
                ])
                .ok()
            });
        let mut info = ImageInfo::new(width, height, ImageFormat::Heic)
            .with_orientation(orientation)
            .with_alpha(has_alpha)
            .with_bit_depth(bit_depth);
        if let Some(cicp) = cicp {
            info = info
                .with_cicp(cicp)
                .with_color_authority(zencodec::decode::ColorAuthority::Cicp);
        }
        if let Some(icc) = self.container.rendition_icc(&item) {
            info = info
                .with_icc_profile(icc.to_vec())
                .with_color_authority(zencodec::decode::ColorAuthority::Icc);
        }
        info = with_item_hdr(info, Some(&item));
        let spec = decoded_spec(buffer.format().layout(), &info).map_err(located)?;
        let claims = buffer.attached_claims();
        let mut buffer = buffer
            .relabel_color(spec.color().clone())
            .map_err_at(|_| HeicError::InvalidData("invalid decoded image spec"))
            .map_err(located)?;
        buffer.assume_claims(claims);
        let buffer = buffer
            .with_origin(color_origin(&info, cicp))
            .with_hdr(hdr_metadata(&info));
        self.check()?;
        publish(buffer, orientation, info.metadata())
    }
}

fn located(error: impl Into<Cause>) -> At<CollectionError> {
    CollectionError::located(error.into())
}

fn publish(
    buffer: PixelBuf,
    orientation: Orientation,
    metadata: zencodec::Metadata,
) -> Selected<ImageOutput> {
    let (width, height) = (buffer.width(), buffer.height());
    let geometry = ImageGeometry {
        canvas_width: width,
        canvas_height: height,
        region: PixelRect {
            x: 0,
            y: 0,
            width,
            height,
        },
    };
    let mut interpretation = ImageInterpretation::packed(geometry, orientation);
    interpretation.composition = Some(Composition::Composited);
    interpretation.source_details.insert(metadata);
    ImageOutput::packed(buffer, Vec::new(), interpretation).map_err(located)
}

#[cfg(all(
    test,
    feature = "backend-rust",
    not(feature = "forbid-software-backend")
))]
mod tests {
    use super::*;
    use zencodec::source::{ReadAtShim, SliceReadAt};

    fn context() -> CollectionOpenContext {
        CollectionOpenContext::new(
            ImageFormat::Heic,
            Composition::Composited,
            SharedPulse::default(),
        )
    }

    #[test]
    fn independent_photos_and_their_thumbnails() {
        let data = include_bytes!("../../testdata/libheif-examples/example.heic");
        let mut source = ReadAtShim(SliceReadAt::new(data));
        let mut images = HeicCollectionFactory::default()
            .open_with(&mut source, context())
            .unwrap();
        let mut roots = images.images().unwrap();
        let first = images.next(&mut roots).unwrap().unwrap();
        let second = images.next(&mut roots).unwrap().unwrap();
        assert!(images.next(&mut roots).unwrap().is_none());

        for id in [&first, &second] {
            let desc = images.describe(id).unwrap();
            let image = images.decode(id, &ImageRequest::new()).unwrap();
            let size = image.interpretation().geometry;
            assert_eq!((size.canvas_width, size.canvas_height), desc.stored_size);
            let mut children = images.children(id).unwrap();
            let thumb = images.next(&mut children).unwrap().unwrap();
            let thumb_size = images.describe(&thumb).unwrap().stored_size;
            assert!(thumb_size.0 < desc.stored_size.0);
            assert!(images.next(&mut children).unwrap().is_none());
            images.decode(&thumb, &ImageRequest::new()).unwrap();
        }
        let mut second_source = ReadAtShim(SliceReadAt::new(data));
        let mut other = HeicCollectionFactory::default()
            .open_with(&mut second_source, context())
            .unwrap();
        let foreign = other.describe(&first).unwrap_err();
        assert!(matches!(
            zencodec::find_cause::<SelectionError>(&foreign),
            Some(SelectionError::ForeignImage)
        ));
    }

    #[test]
    fn primary_alpha_matches_the_native_path() {
        let data = include_bytes!("../../testdata/features/alpha.heic");
        let mut source = ReadAtShim(SliceReadAt::new(data));
        let mut images = HeicCollectionFactory::default()
            .open_with(&mut source, context())
            .unwrap();
        let mut roots = images.images().unwrap();
        let id = images.next(&mut roots).unwrap().unwrap();
        let pixels = images.decode(&id, &ImageRequest::new()).unwrap();
        let native = DecoderConfig::new()
            .decode_request(data)
            .with_apply_orientation(false)
            .decode_yuv()
            .unwrap();
        let expected = native.to_rgba16().unwrap();
        pixels
            .with_pixels(|view| {
                assert_eq!(view.format().layout(), PixelFormat::RGBA16_SRGB.layout());
                for row in 0..view.height() {
                    let start = row as usize * view.width() as usize * 4;
                    let end = start + view.width() as usize * 4;
                    assert_eq!(
                        view.row(row),
                        bytemuck::cast_slice::<u16, u8>(&expected[start..end])
                    );
                }
            })
            .unwrap();
    }

    #[test]
    fn cyclic_photo_relationship_is_rejected() {
        let data = include_bytes!("../../testdata/features/thumb.heic");
        let mut parsed = heif::parse(data, &enough::Unstoppable).unwrap();
        let mut edge = parsed.item_references[0].clone();
        edge.reference_type = FourCC::THMB;
        edge.from_item_id = parsed.primary_item_id;
        edge.to_item_ids = alloc::vec![parsed.primary_item_id];
        parsed.item_references.push(edge);
        let error = items(&parsed, &SharedPulse::default()).unwrap_err();
        assert_eq!(
            zencodec::find_cause::<SelectionError>(error.as_ref()),
            Some(&SelectionError::Cycle)
        );
    }
}
