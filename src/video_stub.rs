//! 非 Windows 平台沒有 Media Foundation：不認得任何影片格式，播放器只回報不支援。

use std::path::Path;

use image::RgbaImage;

#[allow(dead_code)]
pub const EXTENSIONS: &[&str] = &[];

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    pub ready: bool,
    pub has_video: bool,
    pub size: (u32, u32),
    pub error: Option<String>,
}

pub struct Player;

#[allow(dead_code)]
impl Player {
    pub fn open(_: &Path, _: eframe::egui::Context, _: u32, _: f64, _: bool) -> Self {
        Self
    }
    pub fn status(&self) -> Status {
        Status { error: Some("這個平台不支援播放影片".into()), ..Status::default() }
    }
    pub fn take_frame(&self) -> Option<RgbaImage> {
        None
    }
    pub fn play(&self) {}
    pub fn pause(&self) {}
    pub fn toggle(&self) {}
    pub fn seek(&self, _: f64) {}
    pub fn set_volume(&self, _: f64) {}
    pub fn set_muted(&self, _: bool) {}
}
