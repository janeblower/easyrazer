/// Declares the service API once, so a request, its reply type and its level cannot drift
/// apart. Generates `Request` (one variant per method, `Request::level`), the client-side
/// `Api` trait whose methods go through `Api::call`, the service-side `Handler` trait and
/// `dispatch`, which runs a request on a handler and serializes the reply.
macro_rules! api {
    (@level medium) => { $crate::Level::Medium };
    (@level high) => { $crate::Level::High };
    ($($level:ident fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty;)*) => {
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
        #[serde(tag = "method", content = "args")]
        pub enum Request {
            $($name { $($arg: $ty),* },)*
        }

        impl Request {
            /// The lowest client level allowed to make this request.
            pub fn level(&self) -> $crate::Level {
                match self {
                    $(Request::$name { .. } => api!(@level $level),)*
                }
            }
        }

        /// Typed calls to the service.
        pub trait Api {
            fn call<T: serde::de::DeserializeOwned>(&self, req: Request) -> Result<T, String>;

            $(
                fn $name(&self, $($arg: $ty),*) -> Result<$ret, String> {
                    self.call(Request::$name { $($arg),* })
                }
            )*
        }

        /// What the service does for each request. `dispatch` has already checked the level.
        pub trait Handler: Send + Sync + 'static {
            $(fn $name(&self, peer: &$crate::Peer, $($arg: $ty),*) -> Result<$ret, String>;)*

            fn helper(&self, _peer: &$crate::Peer, _msg: $crate::Helper) {}

            /// Connection-level events worth a line in the service log.
            fn log(&self, _line: &str) {}
        }

        pub fn dispatch<H: Handler + ?Sized>(
            handler: &H,
            peer: &$crate::Peer,
            req: Request,
        ) -> Result<serde_json::Value, String> {
            match req {
                $(Request::$name { $($arg),* } => handler
                    .$name(peer, $($arg),*)
                    .and_then(|value| serde_json::to_value(value).map_err(|e| e.to_string())),)*
            }
        }
    };
}
