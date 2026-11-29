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
                fn $name(&self, peer: &$crate::Peer, $($arg: $ty),*) -> Result<$ret, String>;
            )*

            fn helper(&self, _peer: &$crate::Peer, _msg: $crate::Helper) {}

            /// Connection-level events worth a line in the service log.
            fn log(&self, _line: &str) {}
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
