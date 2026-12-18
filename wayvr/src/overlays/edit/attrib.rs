use wlx_common::overlays::StereoMode;

pub trait AttribTabKey: Copy + Send + 'static {
    fn tab_key(&self) -> &'static str;
    fn from_tab_key(key: &str) -> Option<Self>;
}

impl AttribTabKey for StereoMode {
    fn tab_key(&self) -> &'static str {
        match self {
            Self::None => "None",
            Self::LeftRight => "LeftRight",
            Self::RightLeft => "RightLeft",
            Self::TopBottom => "TopBottom",
            Self::BottomTop => "BottomTop",
        }
    }

    fn from_tab_key(key: &str) -> Option<Self> {
        match key {
            "None" => Some(Self::None),
            "LeftRight" => Some(Self::LeftRight),
            "RightLeft" => Some(Self::RightLeft),
            "TopBottom" => Some(Self::TopBottom),
            "BottomTop" => Some(Self::BottomTop),
            _ => None,
        }
    }
}
