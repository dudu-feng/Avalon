use super::*;
use crate::config::{default_config, ObserveMode};

#[test]
fn plan_names_every_possible_recipient_and_deduplicates_same_service() {
    let mut cfg = default_config();
    cfg.models.truncate(1);
    cfg.models[0].name = "chat".into();
    cfg.models[0].url = "http://127.0.0.1:10001".into();
    cfg.models[0].modelname = "chat-model".into();
    cfg.models[0].supports_vision = true;
    cfg.active_model = "chat".into();
    cfg.vision.enabled = true;
    let mut observation = cfg.models[0].clone();
    observation.name = "observation".into();
    observation.url = "http://127.0.0.1:10002".into();
    cfg.vision.model = "observation".into();
    cfg.models.push(observation);
    cfg.vision.observe_mode = ObserveMode::Always;
    assert_eq!(plan::image_send_plan(&cfg).len(), 2);
    cfg.vision.observe_mode = ObserveMode::Lazy;
    assert_eq!(plan::image_send_plan(&cfg).len(), 1);
    cfg.models[0].supports_vision = false;
    assert_eq!(plan::image_send_plan(&cfg).len(), 1);
    cfg.models[0].supports_vision = true;
    cfg.vision.observe_mode = ObserveMode::Always;
    cfg.models[1].url = cfg.models[0].url.clone();
    assert_eq!(plan::image_send_plan(&cfg).len(), 1);
    cfg.vision.enabled = false;
    assert!(plan::image_send_plan(&cfg).is_empty());
}
#[test]
fn identity_changes_with_address_model_and_account_without_exposing_secrets() {
    let mut cfg = default_config();
    cfg.models.truncate(1);
    cfg.active_model = cfg.models[0].name.clone();
    cfg.models[0].supports_vision = true;
    cfg.vision.enabled = true;
    cfg.vision.model.clear();
    cfg.models[0].url="https://private_user:private_password@example.test/api?token=private_query#private_fragment".into();
    cfg.models[0].key = "private_key".into();
    let original = plan::image_send_plan(&cfg);
    let json = serde_json::to_string(&original).unwrap();
    for value in [
        "private_user",
        "private_password",
        "private_query",
        "private_fragment",
        "private_key",
    ] {
        assert!(!json.contains(value));
    }
    cfg.models[0].url.push('x');
    assert_ne!(plan::image_send_plan(&cfg)[0].id, original[0].id);
    cfg.models[0].modelname.push('x');
    let model = plan::image_send_plan(&cfg)[0].id.clone();
    cfg.models[0].modelname.push('y');
    assert_ne!(plan::image_send_plan(&cfg)[0].id, model);
    let before = plan::image_send_plan(&cfg)[0].id.clone();
    cfg.models[0].key.push('x');
    assert_ne!(plan::image_send_plan(&cfg)[0].id, before);
}
