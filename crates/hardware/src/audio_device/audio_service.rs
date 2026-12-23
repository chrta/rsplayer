//! [`AudioInterfaceService`] — owns the active [`VolumeControlDevice`]
//! chosen from settings and serializes access to it; the target of all
//! `SystemCommand` volume operations.

use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use anyhow::Result;
use api_models::common::Volume;

use config::ArcConfiguration;

use super::VolumeControlDevice;
#[cfg(feature = "alsa")]
use super::alsa::AlsaMixer;
use super::software_gain::SoftwareGainVolumeControlDevice;

pub type ArcAudioInterfaceSvc = Arc<AudioInterfaceService>;

use std::sync::Mutex;

pub struct AudioInterfaceService {
    volume_ctrl_device: Mutex<Box<dyn VolumeControlDevice + Sync + Send>>,
}

use super::NoOpVolumeControlDevice;
use super::pipewire::PipewireVolumeControlDevice;
use super::rsp_firmware::RSPlayerFirmwareVolumeControlDevice;
use api_models::common::VolumeCrtlType;
#[cfg(feature = "alsa")]
use api_models::common::{AudioCard, CardMixer};

use crate::usb::ArcUsbService;

/// The mixer that controls the volume of the audio card `card_id`, with the
/// index of that card. Without a mixer of the saved name it is the first one,
/// which the settings page shows as selected: nothing is saved until the user
/// changes the selection, and the name may be left from another card.
#[cfg(feature = "alsa")]
fn find_mixer<'a>(cards: &'a [AudioCard], card_id: &str, mixer_name: Option<&str>) -> Option<(i32, &'a CardMixer)> {
    let card = cards.iter().find(|c| c.id == card_id)?;
    let saved = card.mixers.iter().find(|m| Some(m.name.as_str()) == mixer_name);
    saved.or_else(|| card.mixers.first()).map(|mixer| (card.index, mixer))
}

impl AudioInterfaceService {
    pub fn new(config: &ArcConfiguration, usb_service: Option<ArcUsbService>, software_gain_level: Arc<AtomicU8>) -> Result<Arc<Self>> {
        let settings = config.get_settings();

        let mut volume_ctrl_device: Box<dyn VolumeControlDevice + Send + Sync> = if settings.usb_settings.enabled {
            if usb_service.is_none() {
                return Err(anyhow::anyhow!("USB service is required for RSPlayerFirmware volume control."));
            }
            Box::new(RSPlayerFirmwareVolumeControlDevice::new(
                usb_service.expect("usb_service checked above"),
            ))
        } else {
            match settings.volume_ctrl_settings.ctrl_device {
                #[cfg(feature = "alsa")]
                VolumeCrtlType::Alsa => {
                    let card_id = &settings.alsa_settings.output_device.card_id;
                    let mixer_name = settings.volume_ctrl_settings.alsa_mixer_name.as_deref();
                    let cards = crate::audio_device::alsa::get_all_cards();
                    if let Some((card_index, mixer)) = find_mixer(&cards, card_id, mixer_name) {
                        AlsaMixer::new(card_index, mixer)
                    } else {
                        log::warn!("No ALSA mixer on audio card '{card_id}', the volume cannot be changed");
                        Box::new(NoOpVolumeControlDevice)
                    }
                }
                #[cfg(not(feature = "alsa"))]
                VolumeCrtlType::Alsa => {
                    log::warn!("ALSA volume control requested but ALSA support is not compiled in, using NoOp");
                    Box::new(NoOpVolumeControlDevice)
                }
                VolumeCrtlType::Pipewire => Box::new(PipewireVolumeControlDevice::new()),
                VolumeCrtlType::Software => SoftwareGainVolumeControlDevice::new(software_gain_level),
                VolumeCrtlType::Off => Box::new(NoOpVolumeControlDevice),
            }
        };

        // Restore the saved volume. When none was saved, leave the device at
        // its current level — forcing 0 here would e.g. mute the user's whole
        // desktop when the PipeWire default sink is the control device.
        if let Some(saved) = settings.volume_ctrl_settings.saved_volume {
            volume_ctrl_device.set_vol(saved);
        }

        Ok(Arc::new(Self {
            volume_ctrl_device: Mutex::new(volume_ctrl_device),
        }))
    }

    pub fn get_volume(&self) -> Volume {
        self.volume_ctrl_device.lock().expect("lock poisoned").get_vol()
    }

    pub fn set_volume(&self, value: u8) -> Volume {
        self.volume_ctrl_device.lock().expect("lock poisoned").set_vol(value)
    }
    pub fn volume_up(&self) -> Volume {
        self.volume_ctrl_device.lock().expect("lock poisoned").vol_up()
    }
    pub fn volume_down(&self) -> Volume {
        self.volume_ctrl_device.lock().expect("lock poisoned").vol_down()
    }
}

#[cfg(all(test, feature = "alsa"))]
mod tests {
    use super::find_mixer;
    use api_models::common::{AudioCard, CardMixer};

    fn card(index: i32, id: &str, mixers: &[&str]) -> AudioCard {
        AudioCard {
            id: id.to_string(),
            index,
            mixers: mixers
                .iter()
                .map(|name| CardMixer {
                    index: 0,
                    name: (*name).to_string(),
                    card_id: id.to_string(),
                })
                .collect(),
            ..AudioCard::default()
        }
    }

    #[test]
    fn mixer_belongs_to_the_selected_card() {
        let cards = [
            card(0, "onboard", &["Master", "PCM"]),
            card(1, "digi", &[]),
            card(3, "usb", &["DAC", "PCM"]),
        ];
        let find = |card_id, name| find_mixer(&cards, card_id, name).map(|(index, mixer)| (index, mixer.name.as_str()));

        assert_eq!(find("usb", Some("PCM")), Some((3, "PCM")), "saved mixer");
        assert_eq!(find("usb", None), Some((3, "DAC")), "nothing saved yet");
        assert_eq!(find("usb", Some("Master")), Some((3, "DAC")), "saved for another card");
        assert_eq!(find("digi", Some("PCM")), None, "card without a mixer");
        assert_eq!(find("unplugged", Some("PCM")), None, "card not there");
    }
}
