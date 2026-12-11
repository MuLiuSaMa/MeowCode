//! 线上形状：键序、meta 合并、`seq` 追加。
//!
//! 三条规则都来自 Node 源码，而不是类型声明：
//! - `runtime.ts` 转发子 Agent 事件：`this.emit({ ...event, agentId, parentSessionId, agentDescription })`
//!   —— 变体已声明的键**原地覆盖**，未声明的键按这三个名字的顺序**追加在末尾**；
//! - `server.ts` 的 `broadcast`：`JSON.stringify({ ...event, seq: lastSeq })`
//!   —— `seq` 追加在末尾（事件自带 `seq` 时才是原地覆盖，本协议没有变体声明它）；
//! - `type` 永远在最前，其余字段顺序 = `types.ts` 的声明顺序。

use serde::de::Error as _;
use serde::ser::{self, Impossible, SerializeMap, SerializeStruct, Serializer};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::number::JsNumber;
use crate::variants::{EventPayload, declared_meta_keys};
use crate::{AgentEventMeta, MeowEvent};

/// meta 三个键的名字，顺序即 runtime 追加的顺序（线上层 [`crate::wire_shapes`] 复用）。
pub(crate) const META_KEYS: [&str; 3] = ["agentId", "parentSessionId", "agentDescription"];

/// 把变体结构体的字段写进外层 map，并在写的过程中应用 meta 的合并规则。
///
/// 变体结构体都是 `#[derive(Serialize)]`，只会调用 `serialize_struct`，
/// 所以这个适配器只需要支持「结构体 → 一串 map 条目」这一条路径。
pub(crate) struct VariantFields<'a, M> {
    map: &'a mut M,
    meta: &'a AgentEventMeta,
    /// 变体自己声明了哪些 meta 键（声明过的由变体字段负责输出，不在末尾重复追加）。
    seen: [bool; 3],
}

impl<'a, M: SerializeMap> VariantFields<'a, M> {
    pub(crate) fn new(map: &'a mut M, meta: &'a AgentEventMeta) -> Self {
        Self {
            map,
            meta,
            seen: [false; 3],
        }
    }

    /// 变体字段写完后：把 meta 里变体没声明的键按顺序追加到末尾。
    pub(crate) fn finish(self) -> Result<(), M::Error> {
        let Self { map, meta, seen } = self;
        for (index, key) in META_KEYS.iter().enumerate() {
            if seen[index] {
                continue;
            }
            if let Some(value) = meta.get(index) {
                map.serialize_entry(*key, value)?;
            }
        }
        Ok(())
    }
}

macro_rules! reject {
    ($method:literal) => {
        Err(ser::Error::custom(concat!(
            "MeowEvent 变体只支持结构体字段序列化，不支持 ",
            $method
        )))
    };
}

impl<'a, M: SerializeMap> Serializer for &mut VariantFields<'a, M> {
    type Ok = ();
    type Error = M::Error;
    type SerializeSeq = Impossible<(), M::Error>;
    type SerializeTuple = Impossible<(), M::Error>;
    type SerializeTupleStruct = Impossible<(), M::Error>;
    type SerializeTupleVariant = Impossible<(), M::Error>;
    type SerializeMap = Impossible<(), M::Error>;
    type SerializeStruct = Self;
    type SerializeStructVariant = Impossible<(), M::Error>;

    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(self)
    }

    fn serialize_bool(self, _value: bool) -> Result<Self::Ok, Self::Error> {
        reject!("bool")
    }

    fn serialize_i8(self, _value: i8) -> Result<Self::Ok, Self::Error> {
        reject!("i8")
    }

    fn serialize_i16(self, _value: i16) -> Result<Self::Ok, Self::Error> {
        reject!("i16")
    }

    fn serialize_i32(self, _value: i32) -> Result<Self::Ok, Self::Error> {
        reject!("i32")
    }

    fn serialize_i64(self, _value: i64) -> Result<Self::Ok, Self::Error> {
        reject!("i64")
    }

    fn serialize_u8(self, _value: u8) -> Result<Self::Ok, Self::Error> {
        reject!("u8")
    }

    fn serialize_u16(self, _value: u16) -> Result<Self::Ok, Self::Error> {
        reject!("u16")
    }

    fn serialize_u32(self, _value: u32) -> Result<Self::Ok, Self::Error> {
        reject!("u32")
    }

    fn serialize_u64(self, _value: u64) -> Result<Self::Ok, Self::Error> {
        reject!("u64")
    }

    fn serialize_f32(self, _value: f32) -> Result<Self::Ok, Self::Error> {
        reject!("f32")
    }

    fn serialize_f64(self, _value: f64) -> Result<Self::Ok, Self::Error> {
        reject!("f64")
    }

    fn serialize_char(self, _value: char) -> Result<Self::Ok, Self::Error> {
        reject!("char")
    }

    fn serialize_str(self, _value: &str) -> Result<Self::Ok, Self::Error> {
        reject!("str")
    }

    fn serialize_bytes(self, _value: &[u8]) -> Result<Self::Ok, Self::Error> {
        reject!("bytes")
    }

    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        reject!("none")
    }

    fn serialize_some<T: ?Sized + Serialize>(self, _value: &T) -> Result<Self::Ok, Self::Error> {
        reject!("some")
    }

    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        reject!("unit")
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
        reject!("unit struct")
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        reject!("unit variant")
    }

    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        reject!("newtype struct")
    }

    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, Self::Error> {
        reject!("newtype variant")
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        reject!("seq")
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        reject!("tuple")
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        reject!("tuple struct")
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        reject!("tuple variant")
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        reject!("map")
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        reject!("struct variant")
    }
}

impl<'a, M: SerializeMap> SerializeStruct for &mut VariantFields<'a, M> {
    type Ok = ();
    type Error = M::Error;

    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), Self::Error> {
        let Some(index) = META_KEYS.iter().position(|candidate| *candidate == key) else {
            return self.map.serialize_entry(key, value);
        };
        self.seen[index] = true;
        // 变体自己声明了这个键：runtime 的展开语义是「原地覆盖」，位置不动、值取 meta
        match self.meta.get(index) {
            Some(overridden) => self.map.serialize_entry(key, overridden),
            None => self.map.serialize_entry(key, value),
        }
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Serialize for MeowEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", self.payload.tag())?;
        let mut fields = VariantFields::new(&mut map, &self.meta);
        self.payload.serialize(&mut fields)?;
        fields.finish()?;
        map.end()
    }
}

/// `JSON.stringify({ ...event, seq })`：seq 追加在末尾。
#[derive(Debug, Clone, Copy)]
pub struct WithSeq<'a> {
    event: &'a MeowEvent,
    seq: u64,
}

impl<'a> WithSeq<'a> {
    pub fn new(event: &'a MeowEvent, seq: u64) -> Self {
        Self { event, seq }
    }
}

/// 广播口径的整条帧：`{ ...event, traceId, seq }`。
///
/// `server.ts` 先在 `instance.onEvent((event) => broadcast({ ...event, traceId }))` 里追加
/// `traceId`，再在 `broadcast` 里追加 `seq`，所以两者都在末尾、`traceId` 在前。
pub struct WithFrame<'a> {
    event: &'a MeowEvent,
    trace_id: &'a str,
    seq: u64,
}

impl<'a> WithFrame<'a> {
    pub fn new(event: &'a MeowEvent, trace_id: &'a str, seq: u64) -> Self {
        Self {
            event,
            trace_id,
            seq,
        }
    }
}

impl Serialize for WithFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", self.event.payload.tag())?;
        let mut fields = VariantFields::new(&mut map, &self.event.meta);
        self.event.payload.serialize(&mut fields)?;
        fields.finish()?;
        map.serialize_entry("traceId", self.trace_id)?;
        // Node 的 lastSeq 是 double，走 JS 数字写法
        map.serialize_entry("seq", &JsNumber::from(self.seq))?;
        map.end()
    }
}

impl Serialize for WithSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", self.event.payload.tag())?;
        let mut fields = VariantFields::new(&mut map, &self.event.meta);
        self.event.payload.serialize(&mut fields)?;
        fields.finish()?;
        // Node 的 lastSeq 是 double，走 JS 数字写法
        map.serialize_entry("seq", &JsNumber::from(self.seq))?;
        map.end()
    }
}

impl<'de> Deserialize<'de> for MeowEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = Value::deserialize(deserializer)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| D::Error::custom("MeowEvent 必须是 JSON 对象"))?;
        // 注意：preserve_order 下 `Map::remove` 是 swap_remove —— 会把最后一个键挪到被删的位置，
        // 键序直接乱掉。这里必须用 shift_remove（保持其余键的相对顺序）。
        let tag = object
            .shift_remove("type")
            .and_then(|tag| tag.as_str().map(str::to_owned))
            .ok_or_else(|| D::Error::custom("MeowEvent 缺少 type 字段"))?;

        // meta 键既是来源信息，也可能是变体自己的字段（subagent_* / workflow_gate / child_result）。
        // 变体声明了的键留在对象里让变体结构体读；没声明的键必须摘掉，否则会变成未知字段。
        //
        // 还要还原「这个键是变体字段（原地）还是 meta 追加的（末尾）」，否则回放出来的键序
        // 会和 Node 不一致。判据：meta 追加的键后面只可能跟着其它 meta 键 —— 变体自己的字段
        // 后面必然还有别的非 meta 字段（当前协议里声明了 meta 键的变体都满足这一点）。
        let declared = declared_meta_keys(&tag);
        let ordered: Vec<String> = object.keys().cloned().collect();
        let mut meta = AgentEventMeta::default();
        for (index, key) in META_KEYS.iter().enumerate() {
            let Some(position) = ordered.iter().position(|candidate| candidate == key) else {
                continue;
            };
            let Some(raw) = object.get(*key) else {
                continue;
            };
            let text = raw
                .as_str()
                .ok_or_else(|| D::Error::custom(format!("{key} 必须是字符串")))?;
            meta.set(index, text.to_owned());
            let appended = !ordered[position + 1..]
                .iter()
                .any(|candidate| !META_KEYS.contains(&candidate.as_str()));
            if !declared[index] || appended {
                object.shift_remove(*key);
            }
        }

        let payload = EventPayload::from_tagged(&tag, value).map_err(D::Error::custom)?;
        Ok(MeowEvent { payload, meta })
    }
}
