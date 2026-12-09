//! Reading and setting the IPC-4761 protection of vias.
//!
//! KiCad keeps a via's protection in its pad stack: tenting (solder mask over
//! the via) as `solder_mask_mode` on `front_outer_layers` and
//! `back_outer_layers`, covering and plugging as `covering_mode` and
//! `plugging_mode` on the same two messages, and filling and capping as
//! `filled` and `capped` on `drill`. Each field is either an override of the
//! via's own (yes or no) or "from design rules", the board's default; KiCad
//! writes an override into the via in the board file and leaves a via that
//! follows the rules without one.
//!
//! KiCad's own *Edit Track & Via Properties* sets these by IPC-4761 type, and
//! its type VII (filled and capped) also sets tenting to "no", which opens the
//! solder mask over every via; here each field is set on its own, so a via
//! can be filled, capped, and still tented. The logic works on decoded
//! messages only, so every refusal is testable without KiCad.

use crate::gen::kiapi;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use kiapi::board::types::{
    PadStackOuterLayer, SolderMaskMode, Via, ViaCoveringMode, ViaDrillCappingMode,
    ViaDrillFillingMode, ViaPluggingMode,
};

/// One protection field's setting: an override of the via's own, or the
/// board's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protection {
    Yes,
    No,
    Rules,
}

impl Protection {
    /// `yes`, `no` or `rules`, as the tools spell them.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "yes" => Some(Self::Yes),
            "no" => Some(Self::No),
            "rules" => Some(Self::Rules),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Rules => "rules",
        }
    }
}

/// The fields of a request, in the order the tools name them.
pub const FIELDS: [&str; 8] = [
    "tenting_front",
    "tenting_back",
    "covering_front",
    "covering_back",
    "plugging_front",
    "plugging_back",
    "filling",
    "capping",
];

/// What to set; a field left `None` is not changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViaProtectionRequest {
    pub tenting_front: Option<Protection>,
    pub tenting_back: Option<Protection>,
    pub covering_front: Option<Protection>,
    pub covering_back: Option<Protection>,
    pub plugging_front: Option<Protection>,
    pub plugging_back: Option<Protection>,
    pub filling: Option<Protection>,
    pub capping: Option<Protection>,
}

impl ViaProtectionRequest {
    /// The requested settings as (field, setting) pairs, in [`FIELDS`] order.
    pub fn fields(&self) -> Vec<(&'static str, Option<Protection>)> {
        let values = [
            self.tenting_front,
            self.tenting_back,
            self.covering_front,
            self.covering_back,
            self.plugging_front,
            self.plugging_back,
            self.filling,
            self.capping,
        ];
        FIELDS.iter().copied().zip(values).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.fields().iter().all(|(_, value)| value.is_none())
    }

    /// Whether a via read back from KiCad carries every requested setting.
    pub fn is_met_by(&self, via: &IpcViaProtection) -> bool {
        self.fields()
            .into_iter()
            .zip(via.fields())
            .all(|((_, wanted), (_, read))| wanted.is_none_or(|w| w.as_str() == read))
    }
}

/// A via's protection as KiCad reports it: `yes`, `no`, `rules`, or
/// `unknown` where KiCad sent nothing usable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcViaProtection {
    pub id: String,
    pub net: String,
    pub tenting_front: String,
    pub tenting_back: String,
    pub covering_front: String,
    pub covering_back: String,
    pub plugging_front: String,
    pub plugging_back: String,
    pub filling: String,
    pub capping: String,
}

impl IpcViaProtection {
    /// The settings as (field, value) pairs, in [`FIELDS`] order.
    pub fn fields(&self) -> Vec<(&'static str, &str)> {
        let values = [
            &self.tenting_front,
            &self.tenting_back,
            &self.covering_front,
            &self.covering_back,
            &self.plugging_front,
            &self.plugging_back,
            &self.filling,
            &self.capping,
        ];
        FIELDS
            .iter()
            .copied()
            .zip(values.into_iter().map(String::as_str))
            .collect()
    }
}

fn mask(value: Protection) -> i32 {
    match value {
        Protection::Yes => SolderMaskMode::SmmMasked as i32,
        Protection::No => SolderMaskMode::SmmUnmasked as i32,
        Protection::Rules => SolderMaskMode::SmmFromDesignRules as i32,
    }
}

fn covering(value: Protection) -> i32 {
    match value {
        Protection::Yes => ViaCoveringMode::VcmCovered as i32,
        Protection::No => ViaCoveringMode::VcmUncovered as i32,
        Protection::Rules => ViaCoveringMode::VcmFromDesignRules as i32,
    }
}

fn plugging(value: Protection) -> i32 {
    match value {
        Protection::Yes => ViaPluggingMode::VpmPlugged as i32,
        Protection::No => ViaPluggingMode::VpmUnplugged as i32,
        Protection::Rules => ViaPluggingMode::VpmFromDesignRules as i32,
    }
}

fn filling(value: Protection) -> i32 {
    match value {
        Protection::Yes => ViaDrillFillingMode::VdfmFilled as i32,
        Protection::No => ViaDrillFillingMode::VdfmUnfilled as i32,
        Protection::Rules => ViaDrillFillingMode::VdfmFromDesignRules as i32,
    }
}

fn capping(value: Protection) -> i32 {
    match value {
        Protection::Yes => ViaDrillCappingMode::VdcmCapped as i32,
        Protection::No => ViaDrillCappingMode::VdcmUncapped as i32,
        Protection::Rules => ViaDrillCappingMode::VdcmFromDesignRules as i32,
    }
}

fn set_outer(
    layer: &mut Option<PadStackOuterLayer>,
    tenting: Option<Protection>,
    cover: Option<Protection>,
    plug: Option<Protection>,
) {
    if tenting.is_none() && cover.is_none() && plug.is_none() {
        return;
    }
    let layer = layer.get_or_insert_with(PadStackOuterLayer::default);
    if let Some(value) = tenting {
        layer.solder_mask_mode = mask(value);
    }
    if let Some(value) = cover {
        layer.covering_mode = covering(value);
    }
    if let Some(value) = plug {
        layer.plugging_mode = plugging(value);
    }
}

/// Write the requested settings into a via as KiCad sent it, leaving every
/// other field as it was. Refuses a via without a pad stack or a drill, which
/// KiCad never sends, rather than invent one.
pub fn apply(via: &mut Via, request: &ViaProtectionRequest) -> Result<()> {
    let id = via
        .id
        .as_ref()
        .map(|id| id.value.clone())
        .unwrap_or_default();
    let Some(stack) = via.pad_stack.as_mut() else {
        bail!("via {id} has no pad stack in KiCad's answer; nothing was changed");
    };
    set_outer(
        &mut stack.front_outer_layers,
        request.tenting_front,
        request.covering_front,
        request.plugging_front,
    );
    set_outer(
        &mut stack.back_outer_layers,
        request.tenting_back,
        request.covering_back,
        request.plugging_back,
    );
    if request.filling.is_some() || request.capping.is_some() {
        let Some(drill) = stack.drill.as_mut() else {
            bail!("via {id} has no drill in KiCad's answer; nothing was changed");
        };
        if let Some(value) = request.filling {
            drill.filled = filling(value);
        }
        if let Some(value) = request.capping {
            drill.capped = capping(value);
        }
    }
    Ok(())
}

/// A field's word. KiCad 10 sends a field that follows the design rules with
/// the enum's zero value, not with its `FROM_DESIGN_RULES` value (measured
/// on 10.0.8), so both are "rules"; "unknown" is left for a value the API
/// does not define.
fn word(value: i32, yes: i32, no: i32, rules: i32) -> String {
    if value == yes {
        "yes"
    } else if value == no {
        "no"
    } else if value == rules || value == 0 {
        "rules"
    } else {
        "unknown"
    }
    .to_string()
}

/// KiCad 10 leaves a side's outer-layer message out when tenting, covering
/// and plugging all follow the rules there (measured on 10.0.8), so an
/// absent message is "rules" on all three.
fn outer_words(layer: Option<&PadStackOuterLayer>) -> (String, String, String) {
    let Some(layer) = layer else {
        let rules = || "rules".to_string();
        return (rules(), rules(), rules());
    };
    (
        word(
            layer.solder_mask_mode,
            SolderMaskMode::SmmMasked as i32,
            SolderMaskMode::SmmUnmasked as i32,
            SolderMaskMode::SmmFromDesignRules as i32,
        ),
        word(
            layer.covering_mode,
            ViaCoveringMode::VcmCovered as i32,
            ViaCoveringMode::VcmUncovered as i32,
            ViaCoveringMode::VcmFromDesignRules as i32,
        ),
        word(
            layer.plugging_mode,
            ViaPluggingMode::VpmPlugged as i32,
            ViaPluggingMode::VpmUnplugged as i32,
            ViaPluggingMode::VpmFromDesignRules as i32,
        ),
    )
}

/// A via's protection as the message holds it.
pub fn read(via: &Via) -> IpcViaProtection {
    let stack = via.pad_stack.as_ref();
    let (tenting_front, covering_front, plugging_front) =
        outer_words(stack.and_then(|s| s.front_outer_layers.as_ref()));
    let (tenting_back, covering_back, plugging_back) =
        outer_words(stack.and_then(|s| s.back_outer_layers.as_ref()));
    let drill = stack.and_then(|s| s.drill.as_ref());
    let (filling, capping) = match drill {
        Some(d) => (
            word(
                d.filled,
                ViaDrillFillingMode::VdfmFilled as i32,
                ViaDrillFillingMode::VdfmUnfilled as i32,
                ViaDrillFillingMode::VdfmFromDesignRules as i32,
            ),
            word(
                d.capped,
                ViaDrillCappingMode::VdcmCapped as i32,
                ViaDrillCappingMode::VdcmUncapped as i32,
                ViaDrillCappingMode::VdcmFromDesignRules as i32,
            ),
        ),
        None => ("unknown".to_string(), "unknown".to_string()),
    };
    IpcViaProtection {
        id: via
            .id
            .as_ref()
            .map(|id| id.value.clone())
            .unwrap_or_default(),
        net: via.net.as_ref().map(|n| n.name.clone()).unwrap_or_default(),
        tenting_front,
        tenting_back,
        covering_front,
        covering_back,
        plugging_front,
        plugging_back,
        filling,
        capping,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiapi::board::types::{DrillProperties, Net, PadStack};
    use kiapi::common::types::Kiid;

    /// A via as KiCad sends one after its own type VII: filled and capped,
    /// not tented, the rest overridden to "no".
    fn type_vii_via() -> Via {
        let outer = || PadStackOuterLayer {
            solder_mask_mode: SolderMaskMode::SmmUnmasked as i32,
            covering_mode: ViaCoveringMode::VcmUncovered as i32,
            plugging_mode: ViaPluggingMode::VpmUnplugged as i32,
            ..Default::default()
        };
        Via {
            id: Some(Kiid {
                value: "v1".to_string(),
            }),
            net: Some(Net {
                name: "GND".to_string(),
                ..Default::default()
            }),
            pad_stack: Some(PadStack {
                drill: Some(DrillProperties {
                    filled: ViaDrillFillingMode::VdfmFilled as i32,
                    capped: ViaDrillCappingMode::VdcmCapped as i32,
                    ..Default::default()
                }),
                front_outer_layers: Some(outer()),
                back_outer_layers: Some(outer()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_filled_capped_via_gets_its_tenting_back_from_the_rules_and_keeps_the_rest() {
        let mut via = type_vii_via();
        let request = ViaProtectionRequest {
            tenting_front: Some(Protection::Rules),
            tenting_back: Some(Protection::Rules),
            ..Default::default()
        };
        apply(&mut via, &request).unwrap();
        let read = read(&via);
        assert_eq!(read.tenting_front, "rules");
        assert_eq!(read.tenting_back, "rules");
        assert_eq!(read.covering_front, "no", "an unnamed field is left alone");
        assert_eq!(read.filling, "yes");
        assert_eq!(read.capping, "yes");
        assert!(request.is_met_by(&read));
    }

    #[test]
    fn every_field_takes_each_setting() {
        for value in [Protection::Yes, Protection::No, Protection::Rules] {
            let mut via = type_vii_via();
            let request = ViaProtectionRequest {
                tenting_front: Some(value),
                tenting_back: Some(value),
                covering_front: Some(value),
                covering_back: Some(value),
                plugging_front: Some(value),
                plugging_back: Some(value),
                filling: Some(value),
                capping: Some(value),
            };
            apply(&mut via, &request).unwrap();
            let read = read(&via);
            for (field, got) in read.fields() {
                assert_eq!(got, value.as_str(), "{field}");
            }
            assert!(request.is_met_by(&read));
        }
    }

    #[test]
    fn outer_layers_kicad_left_out_are_created_for_the_fields_named() {
        let mut via = type_vii_via();
        via.pad_stack.as_mut().unwrap().back_outer_layers = None;
        apply(
            &mut via,
            &ViaProtectionRequest {
                tenting_back: Some(Protection::Yes),
                ..Default::default()
            },
        )
        .unwrap();
        let read = read(&via);
        assert_eq!(read.tenting_back, "yes");
        assert_eq!(
            read.covering_back, "rules",
            "not named, so left at zero, which KiCad takes as the rules"
        );
    }

    /// KiCad 10 answers a via that follows the rules with the zero value.
    #[test]
    fn the_zero_value_kicad_sends_for_the_rules_reads_as_rules() {
        let mut via = type_vii_via();
        let stack = via.pad_stack.as_mut().unwrap();
        stack.front_outer_layers.as_mut().unwrap().solder_mask_mode = 0;
        stack.drill.as_mut().unwrap().filled = 0;
        stack.back_outer_layers = None;
        let read = read(&via);
        assert_eq!(read.tenting_front, "rules");
        assert_eq!(read.filling, "rules");
        assert_eq!(read.tenting_back, "rules", "KiCad leaves the message out");
        assert!(ViaProtectionRequest {
            tenting_front: Some(Protection::Rules),
            filling: Some(Protection::Rules),
            ..Default::default()
        }
        .is_met_by(&read));
    }

    #[test]
    fn a_via_without_a_pad_stack_or_drill_is_refused_unchanged() {
        let mut via = type_vii_via();
        via.pad_stack = None;
        let request = ViaProtectionRequest {
            filling: Some(Protection::No),
            ..Default::default()
        };
        assert!(apply(&mut via, &request).is_err());

        let mut via = type_vii_via();
        via.pad_stack.as_mut().unwrap().drill = None;
        let before = via.clone();
        assert!(apply(&mut via, &request).is_err());
        assert_eq!(via, before);
    }

    #[test]
    fn a_readback_that_differs_from_the_request_is_not_met() {
        let read = read(&type_vii_via());
        let request = ViaProtectionRequest {
            tenting_front: Some(Protection::Yes),
            ..Default::default()
        };
        assert!(!request.is_met_by(&read));
        assert!(ViaProtectionRequest::default().is_empty());
        assert_eq!(Protection::parse("rules"), Some(Protection::Rules));
        assert_eq!(Protection::parse("maybe"), None);
    }
}
