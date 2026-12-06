use std::borrow::Cow;

use gpui::{AssetSource, ImageSource, Img, Resource, Result, SharedString, img};

pub(crate) struct StudioAssets;

pub(super) fn image(name: &'static str) -> Img {
    img(ImageSource::Resource(Resource::Embedded(name.into())))
}

impl AssetSource for StudioAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        // Neutral controller diagrams and toolbar icons from Elite Studio · Dark in Penpot.
        let bytes: &'static [u8] = match path {
            "front.png" => include_bytes!("art/front.png"),
            "rear.png" => include_bytes!("art/rear.png"),
            "top.png" => include_bytes!("art/top.png"),
            "icon-controller.svg" => include_bytes!("art/icon-controller.svg"),
            "icon-read.svg" => include_bytes!("art/icon-read.svg"),
            "icon-front.svg" => include_bytes!("art/icon-front.svg"),
            "icon-top.svg" => include_bytes!("art/icon-top.svg"),
            "icon-rear.svg" => include_bytes!("art/icon-rear.svg"),
            "icon-usb.svg" => include_bytes!("art/icon-usb.svg"),
            _ => return Ok(None),
        };
        Ok(Some(Cow::Borrowed(bytes)))
    }

    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}
