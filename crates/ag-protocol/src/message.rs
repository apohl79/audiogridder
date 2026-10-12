//! Framed command messages.
//!
//! A frame is `type: i32 | size: i32 | payload[size]`. Type ids are the ones of
//! the C++ implementation, payloads are msgpack encoded structs.

use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::types::*;
use crate::wire::{Reader, Writer};
use crate::{Error, ErrorKind, MAX_MESSAGE_SIZE, Result, Stream};

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Quit,
    /// Generic answer to a request: return code (0 = ok) and text.
    Result { rc: i32, msg: String },
    /// Request (empty) or answer (filled) of the plugin list.
    PluginList(PluginList),
    AddPlugin(AddPlugin),
    AddPluginResult(AddPluginResult),
    DelPlugin(i32),
    PluginStatus(PluginStatus),
    SetMonoChannels(MonoChannels),
    EditPlugin(EditPlugin),
    HidePlugin(i32),
    GetScreenBounds(i32),
    ScreenBounds(ScreenBounds),
    GetPluginSettings(i32),
    SetPluginSettings(PluginSettings),
    PluginSettings(PluginSettings),
    BypassPlugin(i32),
    UnbypassPlugin(i32),
    ExchangePlugins(Exchange),
    /// Request (empty) or answer of the recently used plugins.
    RecentsList(Vec<PluginDescription>),
    Parameters(Parameters),
    ParameterValue(ParameterValue),
    GetParameterValue(GetParameterValue),
    GetAllParameterValues(i32),
    ParameterGesture(ParameterGesture),
    AllParameterValues(Vec<ParameterValue>),
    Presets(Vec<String>),
    Preset(PresetSelect),
    /// Rescan plugins, `true` wipes the cache first.
    Rescan(bool),
    Restart,
    CpuLoad(ServerLoad),
    ServerError(String),
}

pub mod ty {
    pub const QUIT: i32 = 1;
    pub const RESULT: i32 = 2;
    pub const PLUGIN_LIST: i32 = 10;
    pub const ADD_PLUGIN: i32 = 20;
    pub const ADD_PLUGIN_RESULT: i32 = 21;
    pub const DEL_PLUGIN: i32 = 30;
    pub const PLUGIN_STATUS: i32 = 40;
    pub const SET_MONO_CHANNELS: i32 = 50;
    pub const EDIT_PLUGIN: i32 = 60;
    pub const HIDE_PLUGIN: i32 = 61;
    pub const GET_SCREEN_BOUNDS: i32 = 62;
    pub const SCREEN_BOUNDS: i32 = 63;
    pub const GET_PLUGIN_SETTINGS: i32 = 70;
    pub const SET_PLUGIN_SETTINGS: i32 = 71;
    pub const PLUGIN_SETTINGS: i32 = 72;
    pub const BYPASS_PLUGIN: i32 = 73;
    pub const UNBYPASS_PLUGIN: i32 = 74;
    pub const EXCHANGE_PLUGINS: i32 = 80;
    pub const RECENTS_LIST: i32 = 90;
    pub const PARAMETERS: i32 = 100;
    pub const PARAMETER_VALUE: i32 = 101;
    pub const GET_PARAMETER_VALUE: i32 = 102;
    pub const GET_ALL_PARAMETER_VALUES: i32 = 103;
    pub const PARAMETER_GESTURE: i32 = 104;
    pub const ALL_PARAMETER_VALUES: i32 = 105;
    pub const PRESETS: i32 = 110;
    pub const PRESET: i32 = 111;
    pub const RESCAN: i32 = 120;
    pub const RESTART: i32 = 121;
    pub const CPU_LOAD: i32 = 130;
    pub const SERVER_ERROR: i32 = 200;
}

fn mp<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    Ok(rmp_serde::to_vec_named(v)?)
}

fn unmp<T: DeserializeOwned>(b: &[u8]) -> Result<T> {
    Ok(rmp_serde::from_slice(b)?)
}

fn num(n: i32) -> Vec<u8> {
    n.to_le_bytes().to_vec()
}

fn unnum(b: &[u8]) -> Result<i32> {
    Reader::new(b).i32()
}

impl Message {
    pub fn type_id(&self) -> i32 {
        use Message::*;
        match self {
            Quit => ty::QUIT,
            Result { .. } => ty::RESULT,
            PluginList(_) => ty::PLUGIN_LIST,
            AddPlugin(_) => ty::ADD_PLUGIN,
            AddPluginResult(_) => ty::ADD_PLUGIN_RESULT,
            DelPlugin(_) => ty::DEL_PLUGIN,
            PluginStatus(_) => ty::PLUGIN_STATUS,
            SetMonoChannels(_) => ty::SET_MONO_CHANNELS,
            EditPlugin(_) => ty::EDIT_PLUGIN,
            HidePlugin(_) => ty::HIDE_PLUGIN,
            GetScreenBounds(_) => ty::GET_SCREEN_BOUNDS,
            ScreenBounds(_) => ty::SCREEN_BOUNDS,
            GetPluginSettings(_) => ty::GET_PLUGIN_SETTINGS,
            SetPluginSettings(_) => ty::SET_PLUGIN_SETTINGS,
            PluginSettings(_) => ty::PLUGIN_SETTINGS,
            BypassPlugin(_) => ty::BYPASS_PLUGIN,
            UnbypassPlugin(_) => ty::UNBYPASS_PLUGIN,
            ExchangePlugins(_) => ty::EXCHANGE_PLUGINS,
            RecentsList(_) => ty::RECENTS_LIST,
            Parameters(_) => ty::PARAMETERS,
            ParameterValue(_) => ty::PARAMETER_VALUE,
            GetParameterValue(_) => ty::GET_PARAMETER_VALUE,
            GetAllParameterValues(_) => ty::GET_ALL_PARAMETER_VALUES,
            ParameterGesture(_) => ty::PARAMETER_GESTURE,
            AllParameterValues(_) => ty::ALL_PARAMETER_VALUES,
            Presets(_) => ty::PRESETS,
            Preset(_) => ty::PRESET,
            Rescan(_) => ty::RESCAN,
            Restart => ty::RESTART,
            CpuLoad(_) => ty::CPU_LOAD,
            ServerError(_) => ty::SERVER_ERROR,
        }
    }

    pub fn name(&self) -> &'static str {
        use Message::*;
        match self {
            Quit => "Quit",
            Result { .. } => "Result",
            PluginList(_) => "PluginList",
            AddPlugin(_) => "AddPlugin",
            AddPluginResult(_) => "AddPluginResult",
            DelPlugin(_) => "DelPlugin",
            PluginStatus(_) => "PluginStatus",
            SetMonoChannels(_) => "SetMonoChannels",
            EditPlugin(_) => "EditPlugin",
            HidePlugin(_) => "HidePlugin",
            GetScreenBounds(_) => "GetScreenBounds",
            ScreenBounds(_) => "ScreenBounds",
            GetPluginSettings(_) => "GetPluginSettings",
            SetPluginSettings(_) => "SetPluginSettings",
            PluginSettings(_) => "PluginSettings",
            BypassPlugin(_) => "BypassPlugin",
            UnbypassPlugin(_) => "UnbypassPlugin",
            ExchangePlugins(_) => "ExchangePlugins",
            RecentsList(_) => "RecentsList",
            Parameters(_) => "Parameters",
            ParameterValue(_) => "ParameterValue",
            GetParameterValue(_) => "GetParameterValue",
            GetAllParameterValues(_) => "GetAllParameterValues",
            ParameterGesture(_) => "ParameterGesture",
            AllParameterValues(_) => "AllParameterValues",
            Presets(_) => "Presets",
            Preset(_) => "Preset",
            Rescan(_) => "Rescan",
            Restart => "Restart",
            CpuLoad(_) => "CPULoad",
            ServerError(_) => "ServerError",
        }
    }

    pub fn encode_payload(&self) -> Result<Vec<u8>> {
        use Message::*;
        Ok(match self {
            Quit | Restart => Vec::new(),
            Result { rc, msg } => {
                let mut w = Writer::default();
                w.i32(*rc).bytes(msg.as_bytes());
                w.into_inner()
            }
            PluginList(v) => mp(v)?,
            AddPlugin(v) => mp(v)?,
            AddPluginResult(v) => mp(v)?,
            DelPlugin(n) | HidePlugin(n) | GetScreenBounds(n) | GetPluginSettings(n) | BypassPlugin(n)
            | UnbypassPlugin(n) | GetAllParameterValues(n) => num(*n),
            PluginStatus(v) => mp(v)?,
            SetMonoChannels(v) => mp(v)?,
            EditPlugin(v) => mp(v)?,
            ScreenBounds(v) => mp(v)?,
            SetPluginSettings(v) | PluginSettings(v) => mp(v)?,
            ExchangePlugins(v) => mp(v)?,
            RecentsList(v) => mp(v)?,
            Parameters(v) => mp(v)?,
            ParameterValue(v) => mp(v)?,
            GetParameterValue(v) => mp(v)?,
            ParameterGesture(v) => mp(v)?,
            AllParameterValues(v) => mp(v)?,
            Presets(v) => mp(v)?,
            Preset(v) => mp(v)?,
            Rescan(wipe) => vec![*wipe as u8],
            CpuLoad(v) => mp(v)?,
            ServerError(s) => s.as_bytes().to_vec(),
        })
    }

    pub fn decode(type_id: i32, p: &[u8]) -> Result<Self> {
        use Message::*;
        Ok(match type_id {
            ty::QUIT => Quit,
            ty::RESTART => Restart,
            ty::RESULT => {
                let mut r = Reader::new(p);
                let rc = r.i32()?;
                let rest = r.take(r.remaining())?;
                Result { rc, msg: String::from_utf8_lossy(rest).into_owned() }
            }
            ty::PLUGIN_LIST => PluginList(if p.is_empty() { Default::default() } else { unmp(p)? }),
            ty::ADD_PLUGIN => AddPlugin(unmp(p)?),
            ty::ADD_PLUGIN_RESULT => AddPluginResult(unmp(p)?),
            ty::DEL_PLUGIN => DelPlugin(unnum(p)?),
            ty::PLUGIN_STATUS => PluginStatus(unmp(p)?),
            ty::SET_MONO_CHANNELS => SetMonoChannels(unmp(p)?),
            ty::EDIT_PLUGIN => EditPlugin(unmp(p)?),
            ty::HIDE_PLUGIN => HidePlugin(unnum(p)?),
            ty::GET_SCREEN_BOUNDS => GetScreenBounds(unnum(p)?),
            ty::SCREEN_BOUNDS => ScreenBounds(unmp(p)?),
            ty::GET_PLUGIN_SETTINGS => GetPluginSettings(unnum(p)?),
            ty::SET_PLUGIN_SETTINGS => SetPluginSettings(unmp(p)?),
            ty::PLUGIN_SETTINGS => PluginSettings(unmp(p)?),
            ty::BYPASS_PLUGIN => BypassPlugin(unnum(p)?),
            ty::UNBYPASS_PLUGIN => UnbypassPlugin(unnum(p)?),
            ty::EXCHANGE_PLUGINS => ExchangePlugins(unmp(p)?),
            ty::RECENTS_LIST => RecentsList(if p.is_empty() { Vec::new() } else { unmp(p)? }),
            ty::PARAMETERS => Parameters(unmp(p)?),
            ty::PARAMETER_VALUE => ParameterValue(unmp(p)?),
            ty::GET_PARAMETER_VALUE => GetParameterValue(unmp(p)?),
            ty::GET_ALL_PARAMETER_VALUES => GetAllParameterValues(unnum(p)?),
            ty::PARAMETER_GESTURE => ParameterGesture(unmp(p)?),
            ty::ALL_PARAMETER_VALUES => AllParameterValues(unmp(p)?),
            ty::PRESETS => Presets(unmp(p)?),
            ty::PRESET => Preset(unmp(p)?),
            ty::RESCAN => Rescan(p.first().copied().unwrap_or(0) != 0),
            ty::CPU_LOAD => CpuLoad(if p.is_empty() { Default::default() } else { unmp(p)? }),
            ty::SERVER_ERROR => ServerError(String::from_utf8_lossy(p).into_owned()),
            t => return Err(Error::data(format!("unknown message type {t}"))),
        })
    }

    /// Encodes the full frame (header + payload).
    pub fn encode(&self) -> Result<Vec<u8>> {
        let payload = self.encode_payload()?;
        if payload.len() > MAX_MESSAGE_SIZE {
            return Err(Error::new(
                ErrorKind::Size,
                format!("max size of {MAX_MESSAGE_SIZE} bytes exceeded ({} bytes)", payload.len()),
            ));
        }
        let mut w = Writer::with_capacity(8 + payload.len());
        w.i32(self.type_id()).i32(payload.len() as i32).bytes(&payload);
        Ok(w.into_inner())
    }

    pub fn send(&self, s: &mut Stream) -> Result<()> {
        let frame = self.encode()?;
        s.write_all_timeout(&frame, Duration::from_secs(5))
            .map_err(|e| e.context(&format!("send {}", self.name())))
    }

    /// Waits up to `timeout` for the next message. Returns a timeout error if
    /// nothing arrived; once a header has started to arrive the rest of the
    /// frame has 2 seconds to follow.
    pub fn read(s: &mut Stream, timeout: Duration) -> Result<Self> {
        if !s.wait_readable(timeout)? {
            return Err(Error::timeout("no message"));
        }
        let mut hdr = [0u8; 8];
        s.read_exact_timeout(&mut hdr, Some(Duration::from_secs(2)))
            .map_err(|e| e.context("message header"))?;
        let mut r = Reader::new(&hdr);
        let type_id = r.i32()?;
        let size = r.i32()?;
        if size < 0 || size as usize > MAX_MESSAGE_SIZE {
            return Err(Error::new(ErrorKind::Size, format!("invalid message size {size}")));
        }
        let mut payload = vec![0u8; size as usize];
        s.read_exact_timeout(&mut payload, Some(Duration::from_secs(5)))
            .map_err(|e| e.context("message body"))?;
        Self::decode(type_id, &payload)
    }

    /// Reads the next message and fails if it is not of the expected type.
    pub fn read_expect(s: &mut Stream, timeout: Duration, type_id: i32) -> Result<Self> {
        let m = Self::read(s, timeout)?;
        if m.type_id() != type_id {
            if let Message::ServerError(e) = &m {
                return Err(Error::data(format!("server error: {e}")));
            }
            return Err(Error::data(format!("invalid message type {} ({type_id} expected)", m.type_id())));
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(m: Message) {
        let frame = m.encode().unwrap();
        let mut r = Reader::new(&frame);
        let t = r.i32().unwrap();
        let n = r.i32().unwrap() as usize;
        let p = r.take(n).unwrap();
        assert_eq!(Message::decode(t, p).unwrap(), m);
    }

    #[test]
    fn roundtrip_all() {
        rt(Message::Quit);
        rt(Message::Restart);
        rt(Message::Result { rc: -1, msg: "nope".into() });
        rt(Message::PluginList(PluginList {
            plugins: vec![PluginDescription { id: "clap:x".into(), name: "X".into(), ..Default::default() }],
        }));
        rt(Message::AddPlugin(AddPlugin { id: "builtin:gain".into(), mono_channels: 3, ..Default::default() }));
        rt(Message::AddPluginResult(AddPluginResult { success: true, latency: 64, ..Default::default() }));
        rt(Message::DelPlugin(4));
        rt(Message::PluginStatus(PluginStatus { idx: 1, ok: false, err: "crash".into() }));
        rt(Message::SetMonoChannels(MonoChannels { idx: 0, channels: 0b11 }));
        rt(Message::EditPlugin(EditPlugin { idx: 1, channel: 0, x: 10, y: 20 }));
        rt(Message::HidePlugin(-1));
        rt(Message::ScreenBounds(ScreenBounds { x: 0, y: 0, w: 1920, h: 1080 }));
        rt(Message::SetPluginSettings(PluginSettings { idx: 2, settings: "AAEC".into() }));
        rt(Message::ExchangePlugins(Exchange { idx_a: 0, idx_b: 1 }));
        rt(Message::RecentsList(vec![]));
        rt(Message::ParameterValue(ParameterValue { idx: 0, param_idx: 3, value: 0.25, channel: 1 }));
        rt(Message::AllParameterValues(vec![ParameterValue::default(); 3]));
        rt(Message::Presets(vec!["Init".into(), "Lead".into()]));
        rt(Message::Rescan(true));
        rt(Message::CpuLoad(ServerLoad { cpu: 12.5, workers: 2 }));
        rt(Message::ServerError("boom".into()));
    }

    #[test]
    fn empty_requests_decode() {
        assert_eq!(Message::decode(ty::PLUGIN_LIST, &[]).unwrap(), Message::PluginList(Default::default()));
        assert_eq!(Message::decode(ty::RECENTS_LIST, &[]).unwrap(), Message::RecentsList(vec![]));
        assert!(Message::decode(9999, &[]).is_err());
    }
}
