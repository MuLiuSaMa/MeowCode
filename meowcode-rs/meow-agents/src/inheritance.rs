//! `Object.prototype` 继承成员：Node 的 `in` 运算符与 `??` 都走原型链。
//!
//! 为什么要专门建模：`BUILTIN_AGENTS` / `AGENT_PROFILES` 是普通对象字面量，
//! 所以 `definitionFor("toString")` 拿到的是 `Object.prototype.toString` 而不是回落项
//! （`??` 只在 null/undefined 时回落），`isAgentRole("constructor")` 也返回 true。
//! 「未知角色一律回落 general」这条注释只覆盖自有的未知键；继承键在 Node 里是另一个分支。
//! 契约测试逐个录了这些键，Rust 侧必须给出同样的判定，否则模型幻觉出一个 `toString`
//! 角色时两边会走到不同的定义上。

/// 继承成员的值类型（对应 JS 的 `typeof`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritedKind {
    /// `Object.prototype` 上的方法；`function_name` 是 `Function.prototype.name`。
    Function(&'static str),
    /// `__proto__` 访问器读出来的是 `Object.prototype` 本身。
    Object,
}

/// 一个 `Object.prototype` 成员。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InheritedMember {
    pub key: &'static str,
    pub kind: InheritedKind,
}

impl InheritedMember {
    /// `typeof value` 的字符串。
    pub fn value_type(&self) -> &'static str {
        match self.kind {
            InheritedKind::Function(_) => "function",
            InheritedKind::Object => "object",
        }
    }

    /// `value.name`；对象没有 `name` 属性，Node 侧记为 null。
    pub fn function_name(&self) -> Option<&'static str> {
        match self.kind {
            InheritedKind::Function(name) => Some(name),
            InheritedKind::Object => None,
        }
    }
}

/// V8 里 `Object.prototype` 的全部自有属性（顺序按 `Object.getOwnPropertyNames`）。
const OBJECT_PROTOTYPE_MEMBERS: &[InheritedMember] = &[
    InheritedMember {
        key: "constructor",
        kind: InheritedKind::Function("Object"),
    },
    InheritedMember {
        key: "__defineGetter__",
        kind: InheritedKind::Function("__defineGetter__"),
    },
    InheritedMember {
        key: "__defineSetter__",
        kind: InheritedKind::Function("__defineSetter__"),
    },
    InheritedMember {
        key: "hasOwnProperty",
        kind: InheritedKind::Function("hasOwnProperty"),
    },
    InheritedMember {
        key: "__lookupGetter__",
        kind: InheritedKind::Function("__lookupGetter__"),
    },
    InheritedMember {
        key: "__lookupSetter__",
        kind: InheritedKind::Function("__lookupSetter__"),
    },
    InheritedMember {
        key: "isPrototypeOf",
        kind: InheritedKind::Function("isPrototypeOf"),
    },
    InheritedMember {
        key: "propertyIsEnumerable",
        kind: InheritedKind::Function("propertyIsEnumerable"),
    },
    InheritedMember {
        key: "toString",
        kind: InheritedKind::Function("toString"),
    },
    InheritedMember {
        key: "valueOf",
        kind: InheritedKind::Function("valueOf"),
    },
    InheritedMember {
        key: "toLocaleString",
        kind: InheritedKind::Function("toLocaleString"),
    },
    InheritedMember {
        key: "__proto__",
        kind: InheritedKind::Object,
    },
];

/// 查 `Object.prototype` 上的继承成员（`key in obj` 为真但不是自有键的那部分）。
pub fn inherited_member(key: &str) -> Option<&'static InheritedMember> {
    OBJECT_PROTOTYPE_MEMBERS
        .iter()
        .find(|member| member.key == key)
}

/// 全部继承成员，契约测试据此确认 Node 侧的原型链没有新增/改名成员。
pub fn inherited_members() -> &'static [InheritedMember] {
    OBJECT_PROTOTYPE_MEMBERS
}
