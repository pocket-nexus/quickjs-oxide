//! Conversions between JavaScript values and Rust types, argument tuples,
//! and host functions over converted arguments.

#![allow(private_interfaces)]

use std::any::Any;
use std::rc::Rc;

use super::RuntimeError;
use super::function::{HostFunction, Scope};
use super::ops::{Js, JsResult, View};
use super::value::{CallableRef, ObjectRef, SymbolRef, Value};
use crate::engine::api::error::NativeErrorKind;
use crate::engine::value::JsString;
use crate::engine::value::bigint::JsBigInt;

/// A Rust value made from a JavaScript value, as the specification's
/// conversions make it (`ToNumber`, `ToString`, …). A conversion that may
/// run JavaScript runs it through `js`.
pub trait FromJs: Sized {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self>;

    #[doc(hidden)]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        view.temp(value);
        let lifted = view.lift(value)?;
        Self::from_js(view, lifted)
    }
}

/// A JavaScript value made from a Rust value.
pub trait IntoJs: Sized {
    fn into_js(self, js: &mut impl Js) -> JsResult<Value>;

    #[doc(hidden)]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        let value = self.into_js(view)?;
        view.lower(&value)
    }
}

fn type_error(js: &mut impl Js, message: &str) -> RuntimeError {
    js.throw_error(NativeErrorKind::Type, message)
}

/// `ToInt32` of a number.
fn int32(number: f64) -> i32 {
    uint32(number) as i32
}

/// `ToUint32` of a number.
fn uint32(number: f64) -> u32 {
    if !number.is_finite() {
        return 0;
    }
    number.trunc().rem_euclid(4_294_967_296.0) as u32
}

impl FromJs for Value {
    fn from_js(_: &mut impl Js, value: Value) -> JsResult<Self> {
        Ok(value)
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        view.lift(value)
    }
}

/// `ToBoolean`.
impl FromJs for bool {
    fn from_js(_: &mut impl Js, value: Value) -> JsResult<Self> {
        Ok(value.to_boolean())
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        Ok(view.core.to_boolean(value))
    }
}

/// `ToNumber`.
impl FromJs for f64 {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Int(value) => Ok(f64::from(value)),
            Value::Float(value) => Ok(value),
            other => js.to_number(&other),
        }
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if let Some(number) = value.as_f64() {
            return Ok(number);
        }
        view.temp(value);
        let result = view.core.to_number(value);
        view.complete_with(result)
    }
}

/// `ToInt32`.
impl FromJs for i32 {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Int(value) => Ok(value),
            other => f64::from_js(js, other).map(int32),
        }
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if let Some(int) = value.as_int32() {
            return Ok(int);
        }
        f64::from_core_js(view, value).map(int32)
    }
}

/// `ToUint32`.
impl FromJs for u32 {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Int(value) => Ok(value as u32),
            other => f64::from_js(js, other).map(uint32),
        }
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if let Some(int) = value.as_int32() {
            return Ok(int as u32);
        }
        f64::from_core_js(view, value).map(uint32)
    }
}

/// `ToString`.
impl FromJs for JsString {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::String(text) => Ok(text),
            other => js.to_js_string(&other),
        }
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if value.as_string().is_some() {
            return match view.lift(value)? {
                Value::String(text) => Ok(text),
                _ => Err(RuntimeError::Invariant("a string value")),
            };
        }
        view.temp(value);
        let result = view.core.to_string(value);
        match view.complete(result)? {
            Value::String(text) => Ok(text),
            _ => Err(RuntimeError::Invariant("ToString returned a string")),
        }
    }
}

/// `ToString`, a lone surrogate replaced by U+FFFD.
impl FromJs for String {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        JsString::from_js(js, value).map(|text| text.to_utf8_lossy())
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if let Some(text) = view.core.string_lossy(value) {
            return Ok(text);
        }
        view.temp(value);
        let result = view.core.to_string(value);
        let converted = view.complete_with(result)?;
        Ok(view.core.string_lossy(converted).unwrap_or_default())
    }
}

/// A BigInt primitive; anything else is a `TypeError`.
impl FromJs for JsBigInt {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::BigInt(value) => Ok(value),
            _ => Err(type_error(js, "not a BigInt")),
        }
    }
}

/// A symbol primitive; anything else is a `TypeError`.
impl FromJs for SymbolRef {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Symbol(symbol) => Ok(symbol),
            _ => Err(type_error(js, "not a symbol")),
        }
    }
}

/// `undefined` and `null` are `None`.
impl<T: FromJs> FromJs for Option<T> {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Undefined | Value::Null => Ok(None),
            other => T::from_js(js, other).map(Some),
        }
    }

    #[inline]
    fn from_core_js(view: &mut View<'_>, value: oxide_core::Value) -> JsResult<Self> {
        if value.is_undefined() || value.is_null() {
            Ok(None)
        } else {
            T::from_core_js(view, value).map(Some)
        }
    }
}

/// An array-like: its `length` (`ToLength`), then each index; a non-object
/// is a `TypeError`.
impl<T: FromJs> FromJs for Vec<T> {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        let Value::Object(object) = value else {
            return Err(type_error(js, "not an object"));
        };
        let length: f64 = js.get(&object, "length")?;
        // `ToLength`.
        let length = if length.is_nan() || length <= 0.0 {
            0.0
        } else {
            length.trunc().min(9_007_199_254_740_991.0)
        };
        let mut items = Vec::new();
        let mut index = 0.0;
        while index < length {
            let item = if index < f64::from(u32::MAX) {
                js.get_property(&object, index as u32)?
            } else {
                js.get_property(&object, index.to_string())?
            };
            items.push(T::from_js(js, item)?);
            index += 1.0;
        }
        Ok(items)
    }
}

/// An object; anything else is a `TypeError`.
impl FromJs for ObjectRef {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        match value {
            Value::Object(object) => Ok(object),
            _ => Err(type_error(js, "not an object")),
        }
    }
}

/// A callable object; anything else is a `TypeError`.
impl FromJs for CallableRef {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        if let Value::Object(object) = &value
            && let Some(callable) = js.as_callable(object)?
        {
            return Ok(callable);
        }
        Err(type_error(js, "not a function"))
    }
}

/// The value a host object holds; another value is a `TypeError`.
impl<T: Any> FromJs for Rc<T> {
    fn from_js(js: &mut impl Js, value: Value) -> JsResult<Self> {
        if let Value::Object(object) = &value
            && let Some(data) = js.host_data::<T>(object)?
        {
            return Ok(data);
        }
        let name = std::any::type_name::<T>();
        let name = name.rsplit("::").next().unwrap_or(name);
        Err(type_error(js, &format!("{name} object expected")))
    }
}

impl IntoJs for Value {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(self)
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower(&self)
    }
}

impl IntoJs for &Value {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(self.clone())
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower(self)
    }
}

/// `undefined`.
impl IntoJs for () {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Undefined)
    }

    #[inline]
    fn into_core_js(self, _: &mut View<'_>) -> JsResult<oxide_core::Value> {
        Ok(oxide_core::Value::UNDEFINED)
    }
}

impl IntoJs for bool {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Bool(self))
    }

    #[inline]
    fn into_core_js(self, _: &mut View<'_>) -> JsResult<oxide_core::Value> {
        Ok(oxide_core::Value::bool(self))
    }
}

impl IntoJs for i32 {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Int(self))
    }

    #[inline]
    fn into_core_js(self, _: &mut View<'_>) -> JsResult<oxide_core::Value> {
        Ok(oxide_core::Value::int32(self))
    }
}

impl IntoJs for u32 {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::number(f64::from(self)))
    }

    #[inline]
    fn into_core_js(self, _: &mut View<'_>) -> JsResult<oxide_core::Value> {
        if let Ok(int) = i32::try_from(self) {
            Ok(oxide_core::Value::int32(int))
        } else {
            Ok(oxide_core::Value::number(f64::from(self)))
        }
    }
}

impl IntoJs for f64 {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::number(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower(&Value::number(self))
    }
}

impl IntoJs for JsString {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::String(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower_js_string(&self)
    }
}

impl IntoJs for &JsString {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::String(self.clone()))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower_js_string(self)
    }
}

impl IntoJs for String {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::String(JsString::try_from_utf8(&self)?))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        self.as_str().into_core_js(view)
    }
}

impl IntoJs for &String {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::String(JsString::try_from_utf8(self)?))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        self.as_str().into_core_js(view)
    }
}

impl IntoJs for &str {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::String(JsString::try_from_utf8(self)?))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        let value = view.core.new_string(self)?;
        view.temp(value);
        Ok(value)
    }
}

impl IntoJs for JsBigInt {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::BigInt(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower_bigint(&self)
    }
}

impl IntoJs for &JsBigInt {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::BigInt(self.clone()))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.lower_bigint(self)
    }
}

impl IntoJs for SymbolRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Symbol(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.slot)
    }
}

impl IntoJs for &SymbolRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Symbol(self.clone()))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.slot)
    }
}

impl IntoJs for ObjectRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Object(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.slot)
    }
}

impl IntoJs for &ObjectRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Object(self.clone()))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.slot)
    }
}

impl IntoJs for CallableRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::from(self))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.0.slot)
    }
}

impl IntoJs for &CallableRef {
    fn into_js(self, _: &mut impl Js) -> JsResult<Value> {
        Ok(Value::Object(self.0.clone()))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        view.own(&self.0.slot)
    }
}

/// `None` is `undefined`.
impl<T: IntoJs> IntoJs for Option<T> {
    fn into_js(self, js: &mut impl Js) -> JsResult<Value> {
        match self {
            Some(value) => value.into_js(js),
            None => Ok(Value::Undefined),
        }
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        match self {
            Some(value) => value.into_core_js(view),
            None => Ok(oxide_core::Value::UNDEFINED),
        }
    }
}

/// An array of the converted items.
impl<T: IntoJs> IntoJs for Vec<T> {
    fn into_js(self, js: &mut impl Js) -> JsResult<Value> {
        let items = self
            .into_iter()
            .map(|item| item.into_js(js))
            .collect::<JsResult<Vec<_>>>()?;
        js.new_array_from_values(items).map(Value::Object)
    }

    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        let items = self
            .into_iter()
            .map(|item| item.into_core_js(view))
            .collect::<JsResult<Vec<_>>>()?;
        let result = view.core.new_array_from(&items);
        let array = view.complete_with(result)?;
        let val = oxide_core::Value::object(array);
        view.temp(val);
        Ok(val)
    }
}

/// The value, or the error to throw.
impl<T: IntoJs> IntoJs for Result<T, RuntimeError> {
    fn into_js(self, js: &mut impl Js) -> JsResult<Value> {
        self.and_then(|value| value.into_js(js))
    }

    #[inline]
    fn into_core_js(self, view: &mut View<'_>) -> JsResult<oxide_core::Value> {
        self.and_then(|value| value.into_core_js(view))
    }
}

mod args_sealed {
    pub trait Sealed {}
}

/// Argument lists accepted by [`Js::call_as`] and [`Js::call_method`]:
/// `()`, `(a0,)` .. `(a0, .., a7)` of [`IntoJs`] values, `&[Value]`,
/// `Vec<Value>`, or `[Value; N]`.
pub trait IntoJsArgs: args_sealed::Sealed {
    #[doc(hidden)]
    fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>>;
}

impl args_sealed::Sealed for () {}
impl IntoJsArgs for () {
    #[inline]
    fn into_core_args(self, _: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
        Ok(Vec::new())
    }
}

impl args_sealed::Sealed for &[Value] {}
impl IntoJsArgs for &[Value] {
    #[inline]
    fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
        view.lower_all(self)
    }
}

impl args_sealed::Sealed for Vec<Value> {}
impl IntoJsArgs for Vec<Value> {
    #[inline]
    fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
        view.lower_all(&self)
    }
}

impl<const N: usize> args_sealed::Sealed for [Value; N] {}
impl<const N: usize> IntoJsArgs for [Value; N] {
    #[inline]
    fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
        view.lower_all(&self)
    }
}

impl<const N: usize> args_sealed::Sealed for &[Value; N] {}
impl<const N: usize> IntoJsArgs for &[Value; N] {
    #[inline]
    fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
        view.lower_all(self)
    }
}

macro_rules! tuple_args {
    ($($len:literal: ($($arg:ident),+))*) => {$(
        impl<$($arg: IntoJs),+> args_sealed::Sealed for ($($arg,)+) {}

        impl<$($arg: IntoJs),+> IntoJsArgs for ($($arg,)+) {
            #[allow(non_snake_case)]
            #[inline]
            fn into_core_args(self, view: &mut View<'_>) -> JsResult<Vec<oxide_core::Value>> {
                let ($($arg,)+) = self;
                let mut out = Vec::with_capacity($len);
                $(
                    out.push($arg.into_core_js(view)?);
                )+
                Ok(out)
            }
        }
    )*};
}

tuple_args! {
    1: (A0)
    2: (A0, A1)
    3: (A0, A1, A2)
    4: (A0, A1, A2, A3)
    5: (A0, A1, A2, A3, A4)
    6: (A0, A1, A2, A3, A4, A5)
    7: (A0, A1, A2, A3, A4, A5, A6)
    8: (A0, A1, A2, A3, A4, A5, A6, A7)
}

/// Host functions over converted arguments: a closure over the [`Scope`]
/// and up to eight arguments, each converted by [`FromJs`] (a missing one
/// from `undefined`, extra ones ignored), whose result converts by
/// [`IntoJs`].
macro_rules! typed_host_functions {
    ($(($($arg:ident),+))*) => {$(
        impl<F, R, $($arg),+> HostFunction<($($arg,)+)> for F
        where
            F: Fn(&mut Scope<'_>, $($arg),+) -> JsResult<R> + 'static,
            $($arg: FromJs,)+
            R: IntoJs,
        {
            #[allow(non_snake_case)]
            fn call(&self, scope: &mut Scope<'_>) -> JsResult<Value> {
                let mut index = 0;
                $(
                    let raw = scope.raw_arg(index);
                    let $arg = {
                        let mut view = scope.view();
                        $arg::from_core_js(&mut view, raw)?
                    };
                    index += 1;
                )+
                let _ = index;
                self(scope, $($arg),+)?.into_js(scope)
            }
        }
    )*};
}

typed_host_functions! {
    (A0)
    (A0, A1)
    (A0, A1, A2)
    (A0, A1, A2, A3)
    (A0, A1, A2, A3, A4)
    (A0, A1, A2, A3, A4, A5)
    (A0, A1, A2, A3, A4, A5, A6)
    (A0, A1, A2, A3, A4, A5, A6, A7)
}
