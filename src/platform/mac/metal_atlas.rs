// Modified by Ichiloto from gpui 0.2.2: records each atlas texture it creates and releases
// for get_atlas_memory and accounts for textures through atlas shutdown.
use crate::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, PlatformAtlas,
    Point, Size, platform::AtlasTextureList,
};
use anyhow::{Context as _, Result};
use collections::FxHashMap;
use derive_more::{Deref, DerefMut};
use etagere::BucketedAtlasAllocator;
use metal::Device;
use parking_lot::Mutex;
use std::borrow::Cow;

pub(crate) struct MetalAtlas(Mutex<MetalAtlasState>);

impl MetalAtlas {
    pub(crate) fn new(device: Device) -> Self {
        MetalAtlas(Mutex::new(MetalAtlasState {
            device: AssertSend(device),
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            tiles_by_key: Default::default(),
        }))
    }

    pub(crate) fn metal_texture(&self, id: AtlasTextureId) -> metal::Texture {
        self.0.lock().texture(id).metal_texture.clone()
    }
}

struct MetalAtlasState {
    device: AssertSend<Device>,
    monochrome_textures: AtlasTextureList<MetalAtlasTexture>,
    polychrome_textures: AtlasTextureList<MetalAtlasTexture>,
    tiles_by_key: FxHashMap<AtlasKey, AtlasTile>,
}

impl PlatformAtlas for MetalAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &AtlasKey,
        build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> Result<Option<AtlasTile>> {
        let mut lock = self.0.lock();
        if let Some(tile) = lock.tiles_by_key.get(key) {
            Ok(Some(tile.clone()))
        } else {
            let Some((size, bytes)) = build()? else {
                return Ok(None);
            };
            let tile = lock
                .allocate(size, key.texture_kind())
                .context("failed to allocate")?;
            let texture = lock.texture(tile.texture_id);
            texture.upload(tile.bounds, &bytes);
            lock.tiles_by_key.insert(key.clone(), tile.clone());
            Ok(Some(tile))
        }
    }

    fn remove(&self, key: &AtlasKey) {
        let mut lock = self.0.lock();
        // A texture can hold many keys. Claim this key once, even when
        // the texture is still needed by other images.
        let Some(id) = lock.tiles_by_key.remove(key).map(|tile| tile.texture_id) else {
            return;
        };

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut lock.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut lock.polychrome_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.decrement_ref_count();

            if texture.is_unreferenced() {
                textures.free_list.push(id.index as usize);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }
}

impl MetalAtlasState {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
    ) -> Option<AtlasTile> {
        {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            };

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .find_map(|texture| texture.allocate(size))
            {
                return Some(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind);
        texture.allocate(size)
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
    ) -> &mut MetalAtlasTexture {
        const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
            width: DevicePixels(1024),
            height: DevicePixels(1024),
        };
        // Max texture size on all modern Apple GPUs. Anything bigger than that crashes in validateWithDevice.
        const MAX_ATLAS_SIZE: Size<DevicePixels> = Size {
            width: DevicePixels(16384),
            height: DevicePixels(16384),
        };
        let size = min_size.min(&MAX_ATLAS_SIZE).max(&DEFAULT_ATLAS_SIZE);
        let texture_descriptor = metal::TextureDescriptor::new();
        texture_descriptor.set_width(size.width.into());
        texture_descriptor.set_height(size.height.into());
        let pixel_format;
        let usage;
        match kind {
            AtlasTextureKind::Monochrome => {
                pixel_format = metal::MTLPixelFormat::A8Unorm;
                usage = metal::MTLTextureUsage::ShaderRead;
            }
            AtlasTextureKind::Polychrome => {
                pixel_format = metal::MTLPixelFormat::BGRA8Unorm;
                usage = metal::MTLTextureUsage::ShaderRead;
            }
        }
        texture_descriptor.set_pixel_format(pixel_format);
        texture_descriptor.set_usage(usage);
        let metal_texture = self.device.new_texture(&texture_descriptor);
        crate::record_atlas_texture_created(get_texture_bytes(&metal_texture));

        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
        };

        let index = texture_list.free_list.pop();

        let atlas_texture = MetalAtlasTexture {
            id: AtlasTextureId {
                index: index.unwrap_or(texture_list.textures.len()) as u32,
                kind,
            },
            allocator: etagere::BucketedAtlasAllocator::new(size.into()),
            metal_texture: AssertSend(metal_texture),
            live_atlas_keys: 0,
        };

        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list.textures.get_mut(ix)
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list.textures.last_mut()
        }
        .unwrap()
        .as_mut()
        .unwrap()
    }

    fn texture(&self, id: AtlasTextureId) -> &MetalAtlasTexture {
        let textures = match id.kind {
            crate::AtlasTextureKind::Monochrome => &self.monochrome_textures,
            crate::AtlasTextureKind::Polychrome => &self.polychrome_textures,
        };
        textures[id.index as usize].as_ref().unwrap()
    }
}

struct MetalAtlasTexture {
    id: AtlasTextureId,
    allocator: BucketedAtlasAllocator,
    metal_texture: AssertSend<metal::Texture>,
    live_atlas_keys: u32,
}

/// The bytes a texture's pixels occupy: A8 is one byte a texel, BGRA8 four.
fn get_texture_bytes(texture: &metal::TextureRef) -> usize {
    let texel = match texture.pixel_format() {
        metal::MTLPixelFormat::A8Unorm => 1,
        _ => 4,
    };
    texture.width() as usize * texture.height() as usize * texel
}

impl Drop for MetalAtlasTexture {
    fn drop(&mut self) {
        // The last key can retire a texture during playback. Closing the
        // atlas also drops textures that still contain live keys.
        crate::record_atlas_texture_released(get_texture_bytes(&self.metal_texture));
    }
}

impl MetalAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        let allocation = self.allocator.allocate(size.into())?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: allocation.rectangle.min.into(),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn upload(&self, bounds: Bounds<DevicePixels>, bytes: &[u8]) {
        let region = metal::MTLRegion::new_2d(
            bounds.origin.x.into(),
            bounds.origin.y.into(),
            bounds.size.width.into(),
            bounds.size.height.into(),
        );
        self.metal_texture.replace_region(
            region,
            0,
            bytes.as_ptr() as *const _,
            bounds.size.width.to_bytes(self.bytes_per_pixel()) as u64,
        );
    }

    fn bytes_per_pixel(&self) -> u8 {
        use metal::MTLPixelFormat::*;
        match self.metal_texture.pixel_format() {
            A8Unorm | R8Unorm => 1,
            RGBA8Unorm | BGRA8Unorm => 4,
            _ => unimplemented!(),
        }
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&mut self) -> bool {
        self.live_atlas_keys == 0
    }
}

impl From<Size<DevicePixels>> for etagere::Size {
    fn from(size: Size<DevicePixels>) -> Self {
        etagere::Size::new(size.width.into(), size.height.into())
    }
}

impl From<etagere::Point> for Point<DevicePixels> {
    fn from(value: etagere::Point) -> Self {
        Point {
            x: DevicePixels::from(value.x),
            y: DevicePixels::from(value.y),
        }
    }
}

impl From<etagere::Size> for Size<DevicePixels> {
    fn from(size: etagere::Size) -> Self {
        Size {
            width: DevicePixels::from(size.width),
            height: DevicePixels::from(size.height),
        }
    }
}

impl From<etagere::Rectangle> for Bounds<DevicePixels> {
    fn from(rectangle: etagere::Rectangle) -> Self {
        Bounds {
            origin: rectangle.min.into(),
            size: rectangle.size().into(),
        }
    }
}

#[derive(Deref, DerefMut)]
struct AssertSend<T>(T);

unsafe impl<T> Send for AssertSend<T> {}

/// Run on a Mac with Metal. Two images share one texture, but each has its own lifetime.
#[test]
#[ignore = "requires a Metal device"]
fn removing_one_atlas_key_keeps_its_neighbors_live() {
    let atlas = MetalAtlas::new(Device::system_default().expect("Metal device"));
    let key = |id| {
        AtlasKey::Image(crate::RenderImageParams {
            image_id: crate::ImageId(id),
            frame_index: 0,
        })
    };
    let insert = |key: &AtlasKey| {
        atlas
            .get_or_insert_with(key, &mut || {
                Ok(Some((
                    crate::size(DevicePixels(2), DevicePixels(2)),
                    Cow::Owned(vec![255; 16]),
                )))
            })
            .unwrap()
            .unwrap()
    };
    let lookup = |key: &AtlasKey| atlas.get_or_insert_with(key, &mut || Ok(None)).unwrap();

    let first = key(1);
    let second = key(2);
    let a = insert(&first);
    let b = insert(&second);
    assert_eq!(a.texture_id, b.texture_id);
    atlas.remove(&first);
    assert_eq!(lookup(&first), None, "retired image is still cached");
    atlas.remove(&first);
    assert_eq!(lookup(&second), Some(b.clone()));
    assert_eq!(atlas.0.lock().texture(b.texture_id).live_atlas_keys, 1);

    let replacement = insert(&first);
    assert_eq!(replacement.texture_id, b.texture_id);
    atlas.remove(&second);
    assert_eq!(lookup(&first), Some(replacement));
    atlas.remove(&first);
    let state = atlas.0.lock();
    assert!(state.tiles_by_key.is_empty());
    assert!(state.polychrome_textures.textures.iter().all(Option::is_none));
}

/// Exercise the process counters without other atlases running.
#[test]
#[ignore = "requires a Metal device and an isolated test process"]
fn closing_an_atlas_accounts_for_remaining_textures() {
    let start = crate::get_atlas_memory();
    {
        let atlas = MetalAtlas::new(Device::system_default().expect("Metal device"));
        let insert = |id| {
            let key = AtlasKey::Image(crate::RenderImageParams {
                image_id: crate::ImageId(id),
                frame_index: 0,
            });
            atlas
                .get_or_insert_with(&key, &mut || {
                    Ok(Some((
                        crate::size(DevicePixels(1024), DevicePixels(1024)),
                        Cow::Owned(vec![17; 1024 * 1024 * 4]),
                    )))
                })
                .unwrap()
                .unwrap();
            key
        };
        let first = insert(1);
        let _second = insert(2);
        atlas.remove(&first);
        let live = crate::get_atlas_memory();
        assert_eq!(live.created - start.created, 2);
        assert_eq!(live.released - start.released, 1);
        assert_eq!(live.live_bytes - start.live_bytes, 1024 * 1024 * 4);
    }
    let end = crate::get_atlas_memory();
    assert_eq!(end.live_bytes, start.live_bytes);
    assert_eq!(end.created - start.created, end.released - start.released);
}
