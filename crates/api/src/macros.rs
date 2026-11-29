/// Declares the service API once, so a request, its reply type and its level cannot drift
/// apart. Generates `Request` (one variant per method, `Request::level`), the client-side
/// `Api` trait whose methods go through `Api::call`, the service-side `Handler` trait and
/// `dispatch`, which runs a request on a handler and serializes the reply.
///
/// Attributes on a method go to its variant and trait methods; attributes on an argument
/// go to the variant's field (`#[serde(default)]` and the like). Names the client and the
/// handler already use for themselves are refused at compile time.
macro_rules! api {
    (@level medium) => { $crate::Level::Medium };
    (@level high) => { $crate::Level::High };
    ($(
        $(#[$meta:meta])*
        $level:ident fn $name:ident($($(#[$arg_meta:meta])* $arg:ident: $ty:ty),* $(,)?) -> $ret:ty;
    )*) => {
        /// A method name defined twice here means an API method took one of these names.
        #[allow(dead_code)]
        mod reserved_names {
            fn call() {}
            fn connect() {}
            fn dispatch() {}
            fn gone() {}
            fn helper() {}
            fn level() {}
            fn log() {}
            fn subscribe() {}
            $(fn $name() {})*
        }

        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
        #[serde(tag = "method", content = "args")]
        pub enum Request {
            $(
                $(#[$meta])*
                $name { $($(#[$arg_meta])* $arg: $ty),* },
            )*
        }

        impl Request {
            /// Every method by name, with the lowest client level allowed to call it.
            pub const METHODS: &'static [(&'static str, $crate::Level)] =
                &[$((stringify!($name), api!(@level $level)),)*];

            /// The lowest client level allowed to make this request.
            pub fn level(&self) -> $crate::Level {
                match self {
                    $(Request::$name { .. } => api!(@level $level),)*
                }
            }

            pub fn name(&self) -> &'static str {
                match self {
                    $(Request::$name { .. } => stringify!($name),)*
                }
            }
        }

        /// Typed calls to the service.
        pub trait Api {
            fn call<T: serde::de::DeserializeOwned>(&self, req: Request) -> Result<T, String>;

            $(
                $(#[$meta])*
                fn $name(&self, $($arg: $ty),*) -> Result<$ret, String> {
                    self.call(Request::$name { $($arg),* })
                }
            )*
        }

        /// What the service does for each request. `Server` checks `Request::level`
        /// against the client before calling; `dispatch` does not.
        pub trait Handler: Send + Sync + 'static {
            $(
                $(#[$meta])*
                #[cfg(not(test))]
                fn $name(&self, peer: &$crate::Peer, $($arg: $ty),*) -> Result<$ret, String>;

                // The crate's own tests serve only the methods they exercise.
                $(#[$meta])*
                #[cfg(test)]
                #[allow(unused_variables)]
                fn $name(&self, peer: &$crate::Peer, $($arg: $ty),*) -> Result<$ret, String> {
                    Err(concat!(stringify!($name), " is not served here").into())
                }
            )*


            /// Connection-level events worth a line in the service log.
            fn log(&self, _line: &str) {}

            /// A message from the tray helper or the watcher, which is never answered. Whether
            /// `peer` is the process the service started is the handler's to decide: the server
            /// only knows the connection's level and user.
            fn helper(&self, _peer: &$crate::Peer, _msg: $crate::Helper) {}

            /// The connection of `peer` ended.
            fn gone(&self, _peer: &$crate::Peer) {}
        }

        /// Runs `req` on `handler` and serializes the reply. Checks no level.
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

#[cfg(test)]
mod tests {
    #[allow(dead_code)]
    mod attributed {
        api! {
            /// Documented, with a defaulted argument.
            medium fn get(#[serde(default)] n: u32) -> u32;
        }
    }

    #[test]
    fn argument_attributes_reach_the_request() {
        let req: attributed::Request =
            serde_json::from_str(r#"{"method":"get","args":{}}"#).unwrap();
        assert_eq!(req, attributed::Request::get { n: 0 });
        assert_eq!(req.level(), crate::Level::Medium);
    }
}
