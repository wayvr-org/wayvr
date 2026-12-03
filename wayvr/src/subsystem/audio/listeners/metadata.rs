use crate::subsystem::audio::AudioEvent;
use crate::subsystem::audio::types::APCInner;
use pipewire::metadata::Metadata;
use pipewire::registry::GlobalObject;
use pipewire::spa::utils::dict::DictRef;

impl APCInner {
    pub fn on_metadata(&mut self, obj: &GlobalObject<&DictRef>) {
        if !obj.props.is_some_and(|props| {
            props
                .get("metadata.name")
                .is_some_and(|metadata_name| matches!(metadata_name, "default"))
        }) {
            return;
        }

        let Ok(metadata) = self.registry.bind::<Metadata, &DictRef>(obj) else {
            return;
        };

        let state = self.new_outer();
        let listener = metadata
            .add_listener_local()
            .property(move |_subject, key, _type, value| {
                let Some(key) = key else {
                    return 0;
                };
                let Some(value) = value else {
                    return 0;
                };
                match key {
                    "default.audio.sink" | "default.audio.source" => {
                        let Some(name) = serde_json::from_str::<serde_json::Value>(value)
                            .ok()
                            .and_then(|j| j["name"].as_str().map(str::to_owned))
                        else {
                            return 0;
                        };
                        state.run(|guard| {
                            match key {
                                "default.audio.sink" => {
                                    if let Some(node) = guard.nodes.iter().find(|n| {
                                        n.properties.as_ref().is_some_and(|p| p.name == name)
                                    }) {
                                        let description = node
                                            .properties
                                            .as_ref()
                                            .map(|p| {
                                                p.nick.as_ref().unwrap_or(&p.description).clone()
                                            })
                                            .unwrap();
                                        let volume = node.volume().unwrap_or_default().cbrt();
                                        let mute = node.last_mute.unwrap_or_default();
                                        guard
                                            .output
                                            .events
                                            .send(AudioEvent::DefaultSinkVolume {
                                                description,
                                                volume,
                                                mute,
                                            })
                                            .ok();
                                    }
                                    guard.default_sink = Some(name);
                                }
                                "default.audio.source" => guard.default_source = Some(name),
                                _ => unreachable!(),
                            }
                            guard.publish_snapshot();
                        });
                    }
                    _ => {}
                }
                0
            })
            .register();

        self.metadata_listener = Some(listener);
        self.metadata = Some(metadata);
        self.metadata_id = Some(obj.id);
    }
}
