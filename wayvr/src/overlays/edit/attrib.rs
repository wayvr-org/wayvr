use wlx_common::{
    common::LeftRight,
    overlays::{MouseTransform, StereoMode},
    windowing::Positioning,
};

pub trait SettingKeys: Copy + Send + 'static {
    fn as_str(&self) -> &'static str;
    fn from_str(key: &str) -> Option<Self>;
}

impl SettingKeys for StereoMode {
    fn as_str(&self) -> &'static str {
        match self {
            Self::None => "None",
            Self::LeftRight => "LeftRight",
            Self::RightLeft => "RightLeft",
            Self::TopBottom => "TopBottom",
            Self::BottomTop => "BottomTop",
        }
    }

    fn from_str(key: &str) -> Option<Self> {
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

impl SettingKeys for Positioning {
    fn as_str(&self) -> &'static str {
        match self {
            Positioning::Floating => "Floating",
            Positioning::Anchored => "Anchored",
            Positioning::Static => "Static",
            Positioning::FollowHead { .. } => "FollowHead",
            Positioning::FollowHand { hand, .. } => match hand {
                LeftRight::Left => "FollowHandLeft",
                LeftRight::Right => "FollowHandRight",
            },
        }
    }

    fn from_str(key: &str) -> Option<Self> {
        match key {
            "Floating" => Some(Positioning::Floating),
            "Anchored" => Some(Positioning::Anchored),
            "Static" => Some(Positioning::Static),
            "FollowHead" => Some(Positioning::FollowHead { lerp: 1.0 }),
            "FollowHandLeft" => Some(Positioning::FollowHand {
                hand: LeftRight::Left,
                lerp: 1.0,
            }),
            "FollowHandRight" => Some(Positioning::FollowHand {
                hand: LeftRight::Right,
                lerp: 1.0,
            }),
            _ => None,
        }
    }
}

impl SettingKeys for MouseTransform {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Normal => "Normal",
            Self::Rotated90 => "Rotate90",
            Self::Rotated180 => "Rotate180",
            Self::Rotated270 => "Rotate270",
            Self::Flipped => "Flipped",
            Self::Flipped90 => "Flipped90",
            Self::Flipped180 => "Flipped180",
            Self::Flipped270 => "Flipped270",
        }
    }

    fn from_str(key: &str) -> Option<Self> {
        match key {
            "Default" => Some(Self::Default),
            "Normal" => Some(Self::Normal),
            "Rotate90" => Some(Self::Rotated90),
            "Rotate180" => Some(Self::Rotated180),
            "Rotate270" => Some(Self::Rotated270),
            "Flipped" => Some(Self::Flipped),
            "Flipped90" => Some(Self::Flipped90),
            "Flipped180" => Some(Self::Flipped180),
            "Flipped270" => Some(Self::Flipped270),
            _ => None,
        }
    }
}
