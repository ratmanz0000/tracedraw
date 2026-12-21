//! Isolate the two renderer generations. The caller's queue is first
//! available on render, so the wgpu 30 backend initializes at that point.
use crate::{
    Error, Scene,
    wgpu::{CommandEncoder, Device, Queue, Texture, TextureFormat},
};
#[cfg(feature = "wgpu30")]
use vello_gpu::{RenderTarget, RenderTargetConfig, Renderer, Resources, TextureBindings};
#[cfg(not(feature = "wgpu30"))]
use vello_hybrid::{RenderSize, RenderTargetConfig, Renderer, Resources, TextureBindings};

pub(crate) struct Raster {
    #[cfg(feature = "wgpu30")]
    state: Option<(Renderer, Resources)>,
    #[cfg(not(feature = "wgpu30"))]
    state: (Renderer, Resources),
}

impl Raster {
    #[cfg(feature = "wgpu30")]
    pub(crate) fn compact(&mut self) {
        if let Some((renderer, resources)) = self.state.as_mut() {
            renderer.reset_and_shrink(resources);
        }
    }

    pub(crate) fn new(device: &Device, format: TextureFormat, width: u32, height: u32) -> Self {
        #[cfg(feature = "wgpu30")]
        {
            let _ = (device, format, width, height);
            Self { state: None }
        }
        #[cfg(not(feature = "wgpu30"))]
        Self {
            state: Renderer::new(
                device,
                &RenderTargetConfig {
                    format,
                    width,
                    height,
                },
            ),
        }
    }

    #[cfg(feature = "wgpu30")]
    pub(crate) fn resources(
        &mut self,
        d: &Device,
        q: &Queue,
        width: u16,
        height: u16,
    ) -> &mut Resources {
        &mut self
            .state
            .get_or_insert_with(|| {
                Renderer::new(
                    d,
                    q,
                    &RenderTargetConfig {
                        width,
                        height,
                        format: TextureFormat::Rgba8Unorm,
                    },
                )
            })
            .1
    }

    pub(crate) fn render(
        &mut self,
        scene: &Scene,
        device: &Device,
        queue: &Queue,
        encoder: &mut CommandEncoder,
        texture: &Texture,
    ) -> Result<(), Error> {
        let view = texture.create_view(&Default::default());
        #[cfg(feature = "wgpu30")]
        let result = {
            let config = RenderTargetConfig {
                width: texture
                    .width()
                    .try_into()
                    .map_err(|_| Error::InvalidTarget)?,
                height: texture
                    .height()
                    .try_into()
                    .map_err(|_| Error::InvalidTarget)?,
                format: texture.format(),
            };
            let (renderer, resources) = self
                .state
                .get_or_insert_with(|| Renderer::new(device, queue, &config));
            renderer.render(
                scene,
                resources,
                encoder,
                RenderTarget {
                    view: &view,
                    depth_view: None,
                },
                &TextureBindings::new(),
                Default::default(),
            )
        };
        #[cfg(not(feature = "wgpu30"))]
        let result = {
            let (renderer, resources) = &mut self.state;
            renderer.render(
                scene,
                resources,
                device,
                queue,
                encoder,
                &RenderSize {
                    width: texture.width(),
                    height: texture.height(),
                },
                &view,
                &TextureBindings::new(),
            )
        };
        result.map_err(|_| Error::Render)
    }
}
