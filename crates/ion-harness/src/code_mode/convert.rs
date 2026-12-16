use std::io;

use monty_types::{
    MontyObject, ObjectRef,
    unstable::{self, MontyGraph, MontyNode, NodeId, PushValue},
};
use serde_json::{Map, Number, Value};

use super::{CodeError, CodeLimits};

// Bound host recursion even if a caller raises the VM recursion limit.
const MAX_DEPTH: usize = 128;

pub(super) fn to_json(obj: ObjectRef<'_>, limits: CodeLimits) -> Result<Value, CodeError> {
    let mut room = Room(limits.max_result_bytes);
    decode(obj, limits.max_recursion_depth.min(MAX_DEPTH), &mut room)
}

fn decode(obj: ObjectRef<'_>, depth: usize, room: &mut Room) -> Result<Value, CodeError> {
    match unstable::node(obj) {
        MontyNode::None => room.value(Value::Null),
        MontyNode::Bool(v) => room.value(Value::Bool(*v)),
        MontyNode::Int(v) => room.value(Value::Number((*v).into())),
        MontyNode::BigInt(v) => {
            let n = i64::try_from(v)
                .map(Number::from)
                .or_else(|_| u64::try_from(v).map(Number::from))
                .map_err(|_| {
                    CodeError::Conversion("integer outside the JSON integer range".into())
                })?;
            room.value(Value::Number(n))
        }
        MontyNode::Float(v) => {
            let n = Number::from_f64(*v)
                .ok_or_else(|| CodeError::Conversion("non-finite float".into()))?;
            room.value(Value::Number(n))
        }
        MontyNode::String(s) => {
            room.string(s)?;
            Ok(Value::String(s.clone()))
        }
        MontyNode::List(ids) | MontyNode::Tuple(ids) => {
            let depth = descend(depth)?;
            room.take(2 + ids.len().saturating_sub(1))?;
            let mut items = Vec::new();
            for id in ids {
                items.push(decode(unstable::child(obj, *id), depth, room)?);
            }
            Ok(Value::Array(items))
        }
        MontyNode::Dict(pairs) => {
            let depth = descend(depth)?;
            room.take(2 + pairs.len().saturating_sub(1))?;
            let mut map = Map::new();
            for (key, val) in pairs {
                let key = unstable::child(obj, *key)
                    .as_str()
                    .ok_or_else(|| CodeError::Conversion("dict keys must be strings".into()))?;
                room.string(key)?;
                room.take(1)?;
                map.insert(key.into(), decode(unstable::child(obj, *val), depth, room)?);
            }
            Ok(Value::Object(map))
        }
        _ => Err(CodeError::Conversion(format!(
            "unsupported Python value of type {}",
            obj.type_name()
        ))),
    }
}

pub(super) fn from_json(val: Value, limits: CodeLimits) -> Result<MontyObject, CodeError> {
    let mut room = Room(limits.max_result_bytes);
    let mut graph = MontyGraph::new();
    let id = encode(
        val,
        limits.max_recursion_depth.min(MAX_DEPTH),
        &mut room,
        &mut graph,
    )?;
    unstable::object_from_graph(graph, id).map_err(|err| CodeError::Conversion(err.to_string()))
}

fn encode(
    val: Value,
    depth: usize,
    room: &mut Room,
    graph: &mut MontyGraph,
) -> Result<NodeId, CodeError> {
    let node = match val {
        Value::Null => {
            room.take(4)?;
            MontyNode::None
        }
        Value::Bool(v) => {
            room.take(if v { 4 } else { 5 })?;
            MontyNode::Bool(v)
        }
        Value::Number(n) => {
            room.serialized(&n)?;
            if let Some(v) = n.as_i64() {
                MontyNode::Int(v)
            } else if let Some(v) = n.as_u64() {
                return Ok(v.push_into(graph));
            } else {
                MontyNode::Float(
                    n.as_f64()
                        .ok_or_else(|| CodeError::Conversion("invalid JSON number".into()))?,
                )
            }
        }
        Value::String(s) => {
            room.string(&s)?;
            MontyNode::String(s)
        }
        Value::Array(items) => {
            let depth = descend(depth)?;
            room.take(2 + items.len().saturating_sub(1))?;
            MontyNode::List(
                items
                    .into_iter()
                    .map(|v| encode(v, depth, room, graph))
                    .collect::<Result<Vec<_>, _>>()?,
            )
        }
        Value::Object(map) => {
            let depth = descend(depth)?;
            room.take(2 + map.len().saturating_sub(1))?;
            let mut pairs = Vec::new();
            for (key, val) in map {
                room.string(&key)?;
                room.take(1)?;
                let key = graph.push(MontyNode::String(key));
                pairs.push((key, encode(val, depth, room, graph)?));
            }
            MontyNode::Dict(pairs)
        }
    };
    Ok(graph.push(node))
}

fn descend(depth: usize) -> Result<usize, CodeError> {
    depth
        .checked_sub(1)
        .ok_or_else(|| CodeError::LimitExceeded("JSON nesting depth".into()))
}

struct Room(usize);

impl Room {
    fn take(&mut self, n: usize) -> Result<(), CodeError> {
        self.0 = self
            .0
            .checked_sub(n)
            .ok_or_else(|| CodeError::LimitExceeded("serialized JSON bytes".into()))?;
        Ok(())
    }

    fn value(&mut self, val: Value) -> Result<Value, CodeError> {
        self.serialized(&val)?;
        Ok(val)
    }

    fn string(&mut self, s: &str) -> Result<(), CodeError> {
        if s.len() > self.0 {
            return Err(CodeError::LimitExceeded("serialized JSON bytes".into()));
        }
        self.serialized(s)
    }

    fn serialized(&mut self, val: &(impl serde::Serialize + ?Sized)) -> Result<(), CodeError> {
        serde_json::to_writer(self, val).map_err(|err| CodeError::LimitExceeded(err.to_string()))
    }
}

impl io::Write for Room {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.take(buf.len()).map_err(io::Error::other)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
