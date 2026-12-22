use super::*;
use eframe::{egui, egui_wgpu};
impl Decoder {
    pub fn show(&self, ui: &mut egui::Ui) -> Option<(egui::Rect, (u32, u32))> {
        if let Some(frame) = &self.frame {
            let available = ui.available_size();
            let (canvas, _) = ui.allocate_exact_size(available, egui::Sense::hover());
            let [l, t, r, b] = crate::viewport::Viewport {
                source: frame.size,
                client: (
                    available.x.round().max(1.) as u32,
                    available.y.round().max(1.) as u32,
                ),
            }
            .rect()?;
            let rect = egui::Rect::from_min_max(
                canvas.min + egui::vec2(l as f32, t as f32),
                canvas.min + egui::vec2(r as f32, b as f32),
            );
            self.presented.set(self.presented.get().saturating_add(1));
            ui.painter().add(egui_wgpu::Callback::new_paint_callback(
                rect,
                Present(frame.clone()),
            ));
            Some((rect, frame.size))
        } else {
            None
        }
    }
}

struct Present(Arc<Frame>);

impl egui_wgpu::CallbackTrait for Present {
    fn prepare_submit(&self) {
        if let Some(sync) = &self.0.sync {
            sync.prepare_submit(self.0.surface);
        }
    }

    fn before_submit(&self, queue: &wgpu::Queue) {
        if let Some(sync) = &self.0.sync {
            sync.before_submit(queue);
        }
    }
    fn after_submit(&self) {
        if let Some(sync) = &self.0.sync {
            sync.after_submit();
        }
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        pass: &mut wgpu::RenderPass<'static>,
        _resources: &egui_wgpu::CallbackResources,
    ) {
        if self
            .0
            .sync
            .as_ref()
            .is_some_and(|sync| !sync.selected(self.0.surface))
        {
            return;
        }
        pass.set_pipeline(&self.0.pipeline);
        pass.set_bind_group(0, &self.0.bindings, &[]);
        pass.draw(0..3, 0..1);
    }
}
