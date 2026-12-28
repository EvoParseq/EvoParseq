//! Describe the original P010 video buffer on the video subsurface only.
use super::{
    Connection, Dispatch, GlobalListContents, Native, QueueHandle, WEnum, delegate_noop,
    registry_queue_init, wl_registry,
};
use anyhow::{Context as _, Result, ensure};
use wayland_protocols::wp::{
    color_management::v1::client::{
        wp_color_management_surface_v1 as surface, wp_color_manager_v1 as cm,
        wp_image_description_creator_params_v1 as params, wp_image_description_v1 as desc,
    },
    color_representation::v1::client::{
        wp_color_representation_manager_v1 as rep, wp_color_representation_surface_v1 as rs,
    },
};

#[derive(Default)]
struct Caps {
    parametric: bool,
    perceptual: bool,
    pq: bool,
    bt2020: bool,
    limited: bool,
    ready: bool,
    failure: Option<u32>,
}
impl Caps {
    fn description(&mut self, event: desc::Event) {
        match event {
            desc::Event::Ready { .. } => self.ready = true,
            desc::Event::Failed { cause, .. } => self.failure = Some(cause.into()),
            _ => {}
        }
    }
    fn supported(&self) -> bool {
        self.parametric && self.perceptual && self.pq && self.bt2020 && self.limited
    }
    fn management(&mut self, event: cm::Event) {
        match event {
            cm::Event::SupportedIntent {
                render_intent: WEnum::Value(cm::RenderIntent::Perceptual),
            } => self.perceptual = true,
            cm::Event::SupportedFeature {
                feature: WEnum::Value(cm::Feature::Parametric),
            } => self.parametric = true,
            cm::Event::SupportedTfNamed {
                tf: WEnum::Value(cm::TransferFunction::St2084Pq),
            } => self.pq = true,
            cm::Event::SupportedPrimariesNamed {
                primaries: WEnum::Value(cm::Primaries::Bt2020),
            } => self.bt2020 = true,
            _ => {}
        }
    }
    fn representation(&mut self, event: rep::Event) {
        if matches!(
            event,
            rep::Event::SupportedCoefficientsAndRanges {
                coefficients: WEnum::Value(rs::Coefficients::Bt2020),
                range: WEnum::Value(rs::Range::Limited)
            }
        ) {
            self.limited = true;
        }
    }
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Caps {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<cm::WpColorManagerV1, ()> for Caps {
    fn event(
        state: &mut Self,
        _: &cm::WpColorManagerV1,
        event: cm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.management(event)
    }
}
impl Dispatch<rep::WpColorRepresentationManagerV1, ()> for Caps {
    fn event(
        state: &mut Self,
        _: &rep::WpColorRepresentationManagerV1,
        event: rep::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.representation(event)
    }
}
impl Dispatch<desc::WpImageDescriptionV1, ()> for Caps {
    fn event(
        state: &mut Self,
        _: &desc::WpImageDescriptionV1,
        event: desc::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.description(event);
    }
}
delegate_noop!(Caps:ignore params::WpImageDescriptionCreatorParamsV1);
delegate_noop!(Caps:ignore surface::WpColorManagementSurfaceV1);
delegate_noop!(Caps:ignore rs::WpColorRepresentationSurfaceV1);

pub(crate) struct Description(
    surface::WpColorManagementSurfaceV1,
    rs::WpColorRepresentationSurfaceV1,
);
impl Drop for Description {
    fn drop(&mut self) {
        self.1.destroy();
        self.0.destroy();
    }
}

fn missing_global(reason: &'static str) {
    crate::event_log::record(
        "WARN",
        "wayland_hdr_unavailable",
        serde_json::json!({"reason":reason}),
    );
}
fn log_hdr(reason: &'static str, caps: &Caps) {
    crate::event_log::record(
        "WARN",
        "wayland_hdr_unavailable",
        serde_json::json!({"reason":reason,"parametric":caps.parametric,"perceptual":caps.perceptual,"pq":caps.pq,"bt2020":caps.bt2020,"limited":caps.limited,"cause":caps.failure}),
    );
}
pub(crate) fn configure(native: &Native) -> Result<Description> {
    configure_surface(&native.connection, &native.handles.surface)
}

fn configure_surface(
    connection: &Connection,
    target: &wayland_client::protocol::wl_surface::WlSurface,
) -> Result<Description> {
    let (globals, mut queue) = registry_queue_init::<Caps>(connection)?;
    let q = queue.handle();
    let mut caps = Caps::default();
    let manager: cm::WpColorManagerV1 = globals
        .bind(&q, 1..=1, ())
        .inspect_err(|_| missing_global("color_management_missing"))
        .context("Wayland color management is unavailable")?;
    let result = (|| {
        let representation: rep::WpColorRepresentationManagerV1 = globals
            .bind(&q, 1..=1, ())
            .inspect_err(|_| missing_global("color_representation_missing"))
            .context("Wayland YUV color representation is unavailable")?;
        let result = (|| {
            queue.roundtrip(&mut caps)?;
            if !caps.supported() {
                log_hdr("unsupported_color_description", &caps);
            }
            ensure!(
                caps.supported(),
                "The compositor cannot describe limited-range PQ/BT.2020 video"
            );
            let creator = manager.create_parametric_creator(&q, ());
            creator.set_tf_named(cm::TransferFunction::St2084Pq);
            creator.set_primaries_named(cm::Primaries::Bt2020);
            let image = creator.create(&q, ());
            let sync = queue.roundtrip(&mut caps);
            let description = if caps.ready && caps.failure.is_none() {
                let color = manager.get_surface(target, &q, ());
                let yuv = representation.get_surface(target, &q, ());
                color.set_image_description(&image, cm::RenderIntent::Perceptual);
                yuv.set_coefficients_and_range(rs::Coefficients::Bt2020, rs::Range::Limited);
                Some(Description(color, yuv))
            } else {
                None
            };
            image.destroy();
            sync?;
            description.ok_or_else(|| {
                log_hdr(
                    if caps.failure.is_some() {
                        "description_rejected"
                    } else {
                        "description_not_ready"
                    },
                    &caps,
                );
                anyhow::anyhow!(
                    "Wayland PQ description unavailable, cause {:?}",
                    caps.failure
                )
            })
        })();
        representation.destroy();
        result
    })();
    manager.destroy();
    result
}

#[test]
fn direct_hdr_requires_both_color_protocols() {
    use WEnum::Value;
    let mut caps = Caps::default();
    caps.management(cm::Event::SupportedFeature {
        feature: WEnum::Unknown(999),
    });
    caps.representation(rep::Event::SupportedCoefficientsAndRanges {
        coefficients: Value(rs::Coefficients::Bt2020),
        range: Value(rs::Range::Full),
    });
    for event in [
        cm::Event::SupportedFeature {
            feature: Value(cm::Feature::Parametric),
        },
        cm::Event::SupportedIntent {
            render_intent: Value(cm::RenderIntent::Perceptual),
        },
        cm::Event::SupportedTfNamed {
            tf: Value(cm::TransferFunction::St2084Pq),
        },
        cm::Event::SupportedPrimariesNamed {
            primaries: Value(cm::Primaries::Bt2020),
        },
    ] {
        assert!(!caps.supported());
        caps.management(event);
    }
    assert!(!caps.supported());
    caps.representation(rep::Event::SupportedCoefficientsAndRanges {
        coefficients: Value(rs::Coefficients::Bt2020),
        range: Value(rs::Range::Limited),
    });
    assert!(caps.supported());
    caps.description(desc::Event::Ready { identity: 42 });
    assert!(caps.ready);
    caps.description(desc::Event::Failed {
        cause: WEnum::Unknown(123),
        msg: String::new(),
    });
    assert_eq!(caps.failure, Some(123));
}

#[cfg(test)]
#[path = "wayland_hdr_tests.rs"]
mod tests;
