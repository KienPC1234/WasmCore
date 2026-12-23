//! JNI classes and method IDs resolved once in the library's defining class loader.
use std::sync::OnceLock;

use jni::{Env, JValue, JValueOwned};
use jni::errors::Result;
use jni::ids::{JMethodID, JStaticMethodID};
use jni::objects::{JClass, JObject};
use jni::refs::Global;
use jni::strings::JNIString;
use jni::signature::{Primitive, ReturnType, RuntimeMethodSignature};

use crate::{
    CANCELLED_EXCEPTION_CLASS, EXCEPTION_CLASS, EXIT_EXCEPTION_CLASS, FUEL_EXCEPTION_CLASS,
    HOST_EXCEPTION_CLASS, HostFunctionKind, LOAD_EXCEPTION_CLASS, TIMEOUT_EXCEPTION_CLASS,
    TRAP_EXCEPTION_CLASS,
};

pub(crate) static JNI: OnceLock<Metadata> = OnceLock::new();

pub(crate) fn metadata() -> &'static Metadata {
    JNI.get().expect("JNI_OnLoad completed before native calls")
}

fn global_class(env: &mut Env, name: &str) -> Result<Global<JClass<'static>>> {
    let class = env.find_class(JNIString::new(name))?;
    let global = env.new_global_ref(&class)?;
    env.delete_local_ref(class);
    Ok(global)
}

pub(crate) struct Method {
    class: Global<JClass<'static>>,
    id: JMethodID,
    result: ReturnType,
}

impl Method {
    fn new(
        env: &mut Env,
        class: &str,
        name: &str,
        signature: &str,
        result: ReturnType,
    ) -> Result<Self> {
        let class = global_class(env, class)?;
        let signature = RuntimeMethodSignature::from_str(signature)?;
        let id = env.get_method_id(&*class, JNIString::new(name), signature.method_signature())?;
        Ok(Self { class, id, result })
    }

    pub(crate) fn class(&self) -> &JClass<'static> {
        &self.class
    }

    // SAFETY: callers must supply an instance of this method's class and arguments
    // matching its cached signature. These are checked at registration or unboxing.
    pub(crate) unsafe fn call<'local, const N: usize>(
        &self,
        env: &mut Env<'local>,
        object: &JObject,
        args: [JValue<'_>; N],
    ) -> Result<JValueOwned<'local>> {
        let args = args.map(|arg| arg.as_jni());
        unsafe { env.call_method_unchecked(object, self.id, self.result, &args) }
    }

    // SAFETY: this entry must be a constructor and arguments must match its signature.
    pub(crate) unsafe fn construct<'local, const N: usize>(
        &self,
        env: &mut Env<'local>,
        args: [JValue<'_>; N],
    ) -> Result<JObject<'local>> {
        let args = args.map(|arg| arg.as_jni());
        unsafe { env.new_object_unchecked(self.class(), self.id, &args) }
    }
}

pub(crate) struct BoxedNumber {
    pub(crate) unbox: Method,
    value_of: JStaticMethodID,
}

impl BoxedNumber {
    fn new(
        env: &mut Env,
        class: &str,
        method: &str,
        primitive: Primitive,
        code: &str,
    ) -> Result<Self> {
        let unbox = Method::new(
            env,
            class,
            method,
            &format!("(){code}"),
            ReturnType::Primitive(primitive),
        )?;
        let signature = RuntimeMethodSignature::from_str(format!("({code})L{class};"))?;
        let value_of = env.get_static_method_id(
            unbox.class(), jni::jni_str!("valueOf"), signature.method_signature(),
        )?;
        Ok(Self { unbox, value_of })
    }

    // SAFETY: value must match the cached primitive parameter type.
    pub(crate) unsafe fn box_value<'local>(
        &self,
        env: &mut Env<'local>,
        value: JValue,
    ) -> Result<JObject<'local>> {
        unsafe {
            env.call_static_method_unchecked(
                self.unbox.class(),
                self.value_of,
                ReturnType::Object,
                &[value.as_jni()],
            )
        }?
        .l()
    }
}

pub(crate) struct Metadata {
    pub(crate) object: Global<JClass<'static>>,
    pub(crate) string: Global<JClass<'static>>,
    pub(crate) host_context: Method,
    pub(crate) throwable_string: Method,
    pub(crate) consumer_accept: Method,
    pub(crate) buffer_read_only: Method,
    pub(crate) integer: BoxedNumber,
    pub(crate) long: BoxedNumber,
    pub(crate) float: BoxedNumber,
    pub(crate) double: BoxedNumber,
    host_methods: [Method; 6],
    exceptions: [(&'static str, Method); 10],
}

impl Metadata {
    pub(crate) fn new(env: &mut Env) -> Result<Self> {
        use Primitive::{Boolean, Double, Float, Int, Long, Void};
        use jni::signature::JavaType::{Array, Object, Primitive as P};
        fn constructor(env: &mut Env, class: &str, signature: &str) -> Result<Method> {
            Method::new(
                env,
                class,
                "<init>",
                signature,
                ReturnType::Primitive(Primitive::Void),
            )
        }

        Ok(Self {
            object: global_class(env, "java/lang/Object")?,
            string: global_class(env, "java/lang/String")?,
            host_context: constructor(env, "dev/wasmcore/WasmHostContext", "()V")?,
            throwable_string: Method::new(
                env,
                "java/lang/Throwable",
                "toString",
                "()Ljava/lang/String;",
                Object,
            )?,
            consumer_accept: Method::new(
                env,
                "java/util/function/Consumer",
                "accept",
                "(Ljava/lang/Object;)V",
                P(Void),
            )?,
            buffer_read_only: Method::new(env, "java/nio/Buffer", "isReadOnly", "()Z", P(Boolean))?,
            integer: BoxedNumber::new(env, "java/lang/Integer", "intValue", Int, "I")?,
            long: BoxedNumber::new(env, "java/lang/Long", "longValue", Long, "J")?,
            float: BoxedNumber::new(env, "java/lang/Float", "floatValue", Float, "F")?,
            double: BoxedNumber::new(env, "java/lang/Double", "doubleValue", Double, "D")?,
            host_methods: [
                Method::new(
                    env,
                    "dev/wasmcore/WasmHostFunction",
                    "invoke",
                    "(II)I",
                    P(Int),
                )?,
                Method::new(
                    env,
                    "dev/wasmcore/WasmHostFunctionLong",
                    "invoke",
                    "(JJ)J",
                    P(Long),
                )?,
                Method::new(
                    env,
                    "dev/wasmcore/WasmHostFunctionDouble",
                    "invoke",
                    "(DD)D",
                    P(Double),
                )?,
                Method::new(
                    env,
                    "dev/wasmcore/WasmHostFunctionVoid",
                    "invoke",
                    "(II)V",
                    P(Void),
                )?,
                Method::new(
                    env,
                    "dev/wasmcore/WasmHostFunctionWithMemory",
                    "invoke",
                    "(Ldev/wasmcore/WasmHostContext;II)I",
                    P(Int),
                )?,
                Method::new(
                    env,
                    "dev/wasmcore/WasmDynamicHostFunction",
                    "call",
                    "(Ldev/wasmcore/WasmHostContext;[Ljava/lang/Object;)[Ljava/lang/Object;",
                    Array,
                )?,
            ],
            exceptions: [
                (
                    "java/lang/RuntimeException",
                    constructor(env, "java/lang/RuntimeException", "(Ljava/lang/String;)V")?,
                ),
                (
                    "java/lang/IllegalStateException",
                    constructor(
                        env,
                        "java/lang/IllegalStateException",
                        "(Ljava/lang/String;)V",
                    )?,
                ),
                (
                    EXCEPTION_CLASS,
                    constructor(env, EXCEPTION_CLASS, "(Ljava/lang/String;)V")?,
                ),
                (
                    LOAD_EXCEPTION_CLASS,
                    constructor(env, LOAD_EXCEPTION_CLASS, "(Ljava/lang/String;)V")?,
                ),
                (
                    TRAP_EXCEPTION_CLASS,
                    constructor(
                        env,
                        TRAP_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    )?,
                ),
                (
                    FUEL_EXCEPTION_CLASS,
                    constructor(
                        env,
                        FUEL_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;J)V",
                    )?,
                ),
                (
                    TIMEOUT_EXCEPTION_CLASS,
                    constructor(
                        env,
                        TIMEOUT_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;J)V",
                    )?,
                ),
                (
                    CANCELLED_EXCEPTION_CLASS,
                    constructor(
                        env,
                        CANCELLED_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;)V",
                    )?,
                ),
                (
                    HOST_EXCEPTION_CLASS,
                    constructor(
                        env,
                        HOST_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    )?,
                ),
                (
                    EXIT_EXCEPTION_CLASS,
                    constructor(
                        env,
                        EXIT_EXCEPTION_CLASS,
                        "(Ljava/lang/String;Ljava/lang/String;I)V",
                    )?,
                ),
            ],
        })
    }

    pub(crate) fn host(&self, kind: HostFunctionKind) -> &Method {
        &self.host_methods[kind as usize]
    }

    pub(crate) fn exception(&self, class: &str) -> &Method {
        &self
            .exceptions
            .iter()
            .find(|(name, _)| *name == class)
            .expect("known runtime exception")
            .1
    }
}
