//! The `.proto` file of one package: collected, rendered and checked against a
//! committed copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Write as _};
use std::path::Path;

use super::descriptor::{EnumDescriptor, FieldType, Label, MessageDescriptor, ServiceDescriptor};
use super::{ProtoEnum, ProtoMessage};

/// The messages, enums and services of one protobuf package, registered explicitly, as
/// OpenAPI schemas are.
///
/// Services come from the gRPC adapter's builders (`jenny_grpc::GrpcRoutes`), which
/// register a [`ServiceDescriptor`] per service; their request and response types must
/// have been registered as messages first.
///
/// The package is set here, in code, and never in configuration: the committed file
/// must not change with the deployment (ADR-021, Decisions 2).
#[derive(Debug, Clone)]
pub struct ProtoContract {
    package: String,
    messages: BTreeMap<&'static str, &'static MessageDescriptor>,
    enums: BTreeMap<&'static str, &'static EnumDescriptor>,
    services: BTreeMap<String, ServiceDescriptor>,
}

/// Why a [`ServiceDescriptor`] does not fit a [`ProtoContract`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractError(String);

impl Display for ContractError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ContractError {}

impl ProtoContract {
    /// An empty contract for `package`, such as `"notes.v1"`.
    pub fn new(package: impl Into<String>) -> Self {
        Self {
            package: package.into(),
            messages: BTreeMap::new(),
            enums: BTreeMap::new(),
            services: BTreeMap::new(),
        }
    }

    /// Add a message, and every message and enum it refers to, transitively.
    ///
    /// # Panics
    ///
    /// When two different types would have the same name in the package, or an enum
    /// value's name clashes with another definition: protobuf scopes enum values in the
    /// package, beside the types.
    pub fn message<T: ProtoMessage>(mut self) -> Self {
        self.add_message(T::descriptor());
        self.check_names();
        self
    }

    /// Add an enum no registered message refers to.
    ///
    /// # Panics
    ///
    /// As [`message`](Self::message).
    pub fn enumeration<T: ProtoEnum>(mut self) -> Self {
        self.add_enum(T::descriptor());
        self.check_names();
        self
    }

    /// Add a gRPC service. It must sit in this package, and its methods' request and
    /// response messages must have been registered with [`message`](Self::message):
    /// the contract is the explicit list of what the service exposes (ADR-021,
    /// Decisions 3), and a type that slipped past it would be a message no committed
    /// `.proto` describes.
    ///
    /// Fails on a service of another package, a type missing from the contract, a
    /// service registered twice, or a method declared twice.
    pub fn try_service(mut self, service: ServiceDescriptor) -> Result<Self, ContractError> {
        let fail = |message: String| Err(ContractError(message));
        if service.package() != self.package {
            return fail(format!(
                "the gRPC service `{}` is not in the contract's package `{}`",
                service.name, self.package
            ));
        }
        if self.services.contains_key(&service.name) {
            return fail(format!(
                "the gRPC service `{}` is registered twice",
                service.name
            ));
        }
        let mut names = BTreeSet::new();
        for method in &service.methods {
            if !names.insert(method.name.as_str()) {
                return fail(format!(
                    "`{}` declares the method `{}` twice",
                    service.name, method.name
                ));
            }
            for (role, message) in [("request", method.input), ("response", method.output)] {
                match self.messages.get(message.name) {
                    Some(known) if std::ptr::eq(*known, message) => {}
                    _ => {
                        return fail(format!(
                            "the {role} type `{}` of `/{}/{}` is not in the contract of `{}`: \
                             register it with `.message::<{}>()`",
                            message.name, service.name, method.name, self.package, message.name
                        ));
                    }
                }
            }
        }
        self.services.insert(service.name.clone(), service);
        Ok(self)
    }

    /// [`try_service`](Self::try_service), for a test.
    ///
    /// # Panics
    ///
    /// When `try_service` fails.
    pub fn service(self, service: ServiceDescriptor) -> Self {
        self.try_service(service)
            .unwrap_or_else(|error| panic!("{error}"))
    }

    /// The package name.
    pub fn package(&self) -> &str {
        &self.package
    }

    /// Every registered message, by name.
    pub fn messages(&self) -> impl Iterator<Item = &'static MessageDescriptor> + '_ {
        self.messages.values().copied()
    }

    /// Every registered enum, by name.
    pub fn enums(&self) -> impl Iterator<Item = &'static EnumDescriptor> + '_ {
        self.enums.values().copied()
    }

    /// Every registered service, by name.
    pub fn services(&self) -> impl Iterator<Item = &ServiceDescriptor> + '_ {
        self.services.values()
    }

    fn add_message(&mut self, descriptor: &'static MessageDescriptor) {
        if let Some(known) = self.messages.get(descriptor.name) {
            assert!(
                std::ptr::eq(*known, descriptor),
                "two different types are named `{}` in protobuf package `{}`",
                descriptor.name,
                self.package
            );
            return;
        }
        self.messages.insert(descriptor.name, descriptor);
        for field in descriptor.fields {
            self.add_type(&field.ty);
        }
    }

    fn add_enum(&mut self, descriptor: &'static EnumDescriptor) {
        if let Some(known) = self.enums.get(descriptor.name) {
            assert!(
                std::ptr::eq(*known, descriptor),
                "two different types are named `{}` in protobuf package `{}`",
                descriptor.name,
                self.package
            );
            return;
        }
        self.enums.insert(descriptor.name, descriptor);
    }

    fn add_type(&mut self, ty: &FieldType) {
        match ty {
            FieldType::Message(descriptor) => self.add_message(descriptor()),
            FieldType::Enum(descriptor) => self.add_enum(descriptor()),
            FieldType::Map(key, value) => {
                self.add_type(key);
                self.add_type(value);
            }
            FieldType::Scalar(_) | FieldType::WellKnown(_) => {}
        }
    }

    /// Types and enum values share the package's namespace.
    fn check_names(&self) {
        let mut seen: BTreeMap<&str, String> = BTreeMap::new();
        let mut claim = |name: &'static str, what: String| {
            if let Some(earlier) = seen.insert(name, what.clone()) {
                panic!(
                    "`{name}` names both {earlier} and {what} in protobuf package `{}`",
                    self.package
                );
            }
        };
        for name in self.messages.keys() {
            claim(name, format!("message {name}"));
        }
        for (name, descriptor) in &self.enums {
            claim(name, format!("enum {name}"));
            claim(descriptor.unspecified, format!("a value of enum {name}"));
            for value in descriptor.values {
                claim(value.name, format!("a value of enum {name}"));
            }
        }
    }

    /// The `.proto` file: deterministic, with definitions sorted by name, fields by
    /// number, and every field's `json_name`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("// Rendered by jenny's ProtoContract from the Dto derives. Do not edit:\n");
        out.push_str(
            "// change the Rust types, then rerun the contract test with UPDATE_PROTO=1.\n",
        );
        out.push_str("syntax = \"proto3\";\n\n");
        let _ = writeln!(out, "package {};", self.package);

        let imports: BTreeSet<&str> = self
            .messages
            .values()
            .flat_map(|message| message.fields)
            .filter_map(|field| well_known_import(&field.ty))
            .collect();
        if !imports.is_empty() {
            out.push('\n');
            for import in imports {
                let _ = writeln!(out, "import \"{import}\";");
            }
        }

        let mut definitions: Vec<(&str, Definition)> = self
            .messages
            .iter()
            .map(|(name, message)| (*name, Definition::Message(message)))
            .chain(
                self.enums
                    .iter()
                    .map(|(name, descriptor)| (*name, Definition::Enum(descriptor))),
            )
            .collect();
        definitions.sort_by_key(|(name, _)| *name);
        for (_, definition) in definitions {
            out.push('\n');
            match definition {
                Definition::Message(message) => render_message(&mut out, message),
                Definition::Enum(descriptor) => render_enum(&mut out, descriptor),
            }
        }
        for service in self.services.values() {
            out.push('\n');
            render_service(&mut out, service);
        }
        out
    }

    /// Compare with a file [`render`](Self::render) wrote earlier, as `buf breaking`
    /// does: changing a field's number, type, label or names, removing a field or enum
    /// value without reserving both its number and its name, reusing a reserved number or name, dropping
    /// a reservation, removing a message, enum, service or method, or changing a
    /// method's request or response type or streaming breaks the contract. Adding
    /// fields, messages, enums, enum values, services and methods does not.
    ///
    /// Only files `render` wrote are understood; this is not a `.proto` parser.
    pub fn check_compatible(&self, committed: &str) -> Result<(), Incompatible> {
        let old = match parse(committed) {
            Ok(old) => old,
            Err(problem) => {
                return Err(Incompatible {
                    problems: vec![format!("the committed file cannot be read: {problem}")],
                });
            }
        };
        let new = parse(&self.render()).expect("jenny reads what it renders");
        let problems = compare(&old, &new);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Incompatible { problems })
        }
    }

    /// The contract test: the committed file at `path` must be exactly what
    /// [`render`](Self::render) produces now.
    ///
    /// With `UPDATE_PROTO=1` in the environment, it writes the file instead, creating
    /// it if need be. Otherwise any difference fails, with the breaking changes listed
    /// (see [`check_compatible`](Self::check_compatible)) and the new text printed, so
    /// that a compatible change is committed deliberately too.
    ///
    /// # Panics
    ///
    /// When the file differs or cannot be read or written: it is meant for a test.
    pub fn assert_committed(&self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        let rendered = self.render();
        let update = std::env::var("UPDATE_PROTO").is_ok_and(|value| value == "1");
        let committed = match std::fs::read_to_string(path) {
            Ok(committed) => Some(committed),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("cannot read {}: {error}", path.display()),
        };
        // A checkout with `autocrlf` must not fail a file that only differs in line ends.
        let committed = committed.map(|text| text.replace("\r\n", "\n"));
        if committed.as_deref() == Some(rendered.as_str()) {
            return;
        }
        if update {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .unwrap_or_else(|error| panic!("cannot create {}: {error}", parent.display()));
            }
            std::fs::write(path, &rendered)
                .unwrap_or_else(|error| panic!("cannot write {}: {error}", path.display()));
            return;
        }
        let verdict = match committed {
            None => "does not exist yet".to_string(),
            Some(committed) => match self.check_compatible(&committed) {
                Ok(()) => "is out of date; the change is compatible".to_string(),
                Err(incompatible) => format!("is out of date, and the change {incompatible}"),
            },
        };
        panic!(
            "{} {verdict}\n\nRerun this test with UPDATE_PROTO=1 to write it, and commit it. \
             The rendered contract:\n\n{rendered}",
            path.display()
        );
    }
}

enum Definition {
    Message(&'static MessageDescriptor),
    Enum(&'static EnumDescriptor),
}

/// What breaks the clients of a committed contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incompatible {
    /// One readable sentence per problem.
    pub problems: Vec<String>,
}

impl Display for Incompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "breaks the committed contract:")?;
        for problem in &self.problems {
            writeln!(f, "  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Incompatible {}

fn well_known_import(ty: &FieldType) -> Option<&'static str> {
    match ty {
        FieldType::WellKnown(known) => Some(known.import()),
        FieldType::Map(_, value) => well_known_import(value),
        _ => None,
    }
}

fn render_doc(out: &mut String, indent: &str, doc: &[&str]) {
    for line in doc {
        if line.is_empty() {
            let _ = writeln!(out, "{indent}//");
        } else {
            let _ = writeln!(out, "{indent}// {line}");
        }
    }
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn render_reserved(out: &mut String, indent: &str, numbers: &[u32], names: &[&str]) {
    let mut numbers = numbers.to_vec();
    numbers.sort_unstable();
    if !numbers.is_empty() {
        let list: Vec<String> = numbers.iter().map(u32::to_string).collect();
        let _ = writeln!(out, "{indent}reserved {};", list.join(", "));
    }
    let mut names = names.to_vec();
    names.sort_unstable();
    if !names.is_empty() {
        let list: Vec<String> = names.iter().map(|name| quoted(name)).collect();
        let _ = writeln!(out, "{indent}reserved {};", list.join(", "));
    }
}

fn render_message(out: &mut String, message: &MessageDescriptor) {
    render_doc(out, "", message.doc);
    let _ = writeln!(out, "message {} {{", message.name);
    let mut fields: Vec<_> = message.fields.iter().collect();
    fields.sort_by_key(|field| field.number);
    let indent = if let Some(oneof) = message.oneof {
        let _ = writeln!(out, "  oneof {oneof} {{");
        "    "
    } else {
        "  "
    };
    for field in fields {
        render_doc(out, indent, field.doc);
        let label = match field.label {
            Label::Repeated => "repeated ",
            Label::Optional if !field.ty.is_message() => "optional ",
            Label::Optional | Label::Singular => "",
        };
        let _ = writeln!(
            out,
            "{indent}{label}{} {} = {} [json_name = {}];",
            field.ty.proto_name(),
            field.name,
            field.number,
            quoted(field.json_name)
        );
    }
    if message.oneof.is_some() {
        out.push_str("  }\n");
    }
    render_reserved(out, "  ", message.reserved_numbers, message.reserved_names);
    out.push_str("}\n");
}

fn render_enum(out: &mut String, descriptor: &EnumDescriptor) {
    render_doc(out, "", descriptor.doc);
    let _ = writeln!(out, "enum {} {{", descriptor.name);
    let _ = writeln!(out, "  {} = 0;", descriptor.unspecified);
    let mut values: Vec<_> = descriptor.values.iter().collect();
    values.sort_by_key(|value| value.number);
    for value in values {
        render_doc(out, "  ", value.doc);
        let _ = writeln!(out, "  {} = {};", value.name, value.number);
    }
    render_reserved(
        out,
        "  ",
        descriptor.reserved_numbers,
        descriptor.reserved_names,
    );
    out.push_str("}\n");
}

fn render_service(out: &mut String, service: &ServiceDescriptor) {
    let doc: Vec<&str> = service.doc.iter().map(String::as_str).collect();
    render_doc(out, "", &doc);
    let _ = writeln!(out, "service {} {{", service.short_name());
    let mut methods: Vec<_> = service.methods.iter().collect();
    methods.sort_by(|a, b| a.name.cmp(&b.name));
    for method in methods {
        let stream = |streaming: bool| if streaming { "stream " } else { "" };
        let _ = writeln!(
            out,
            "  rpc {}({}{}) returns ({}{});",
            method.name,
            stream(method.client_streaming),
            method.input.name,
            stream(method.server_streaming),
            method.output.name
        );
    }
    out.push_str("}\n");
}

// Reading a rendered file back, for the comparison.

#[derive(Debug, Default)]
struct File {
    package: String,
    messages: BTreeMap<String, Message>,
    enums: BTreeMap<String, Enum>,
    /// Each service's methods, by name, with their signature as written:
    /// `(NoteId) returns (stream Note)`.
    services: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Default)]
struct Message {
    fields: BTreeMap<u32, Field>,
    reserved_numbers: BTreeSet<u32>,
    reserved_names: BTreeSet<String>,
}

#[derive(Debug, PartialEq)]
struct Field {
    name: String,
    json_name: String,
    /// Label and type as written: `optional int64`, `repeated Note`, `map<string, int64>`.
    ty: String,
    oneof: Option<String>,
}

#[derive(Debug, Default)]
struct Enum {
    values: BTreeMap<i32, String>,
    reserved_numbers: BTreeSet<u32>,
    reserved_names: BTreeSet<String>,
}

enum Block {
    Message(String),
    Oneof(String, String),
    Enum(String),
    Service(String),
}

fn parse(text: &str) -> Result<File, String> {
    let mut file = File::default();
    let mut stack: Vec<Block> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        let at = |problem: &str| format!("line {}: {problem}: `{line}`", index + 1);
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line == "}" {
            stack.pop().ok_or_else(|| at("unexpected `}`"))?;
            continue;
        }
        if let Some(name) = block_name(line, "message ") {
            if !stack.is_empty() {
                return Err(at("nested message"));
            }
            file.messages.insert(name.clone(), Message::default());
            stack.push(Block::Message(name));
            continue;
        }
        if let Some(name) = block_name(line, "enum ") {
            if !stack.is_empty() {
                return Err(at("nested enum"));
            }
            file.enums.insert(name.clone(), Enum::default());
            stack.push(Block::Enum(name));
            continue;
        }
        if let Some(name) = block_name(line, "service ") {
            if !stack.is_empty() {
                return Err(at("nested service"));
            }
            file.services.insert(name.clone(), BTreeMap::new());
            stack.push(Block::Service(name));
            continue;
        }
        if let Some(name) = block_name(line, "oneof ") {
            let Some(Block::Message(message)) = stack.last() else {
                return Err(at("oneof outside a message"));
            };
            let message = message.clone();
            stack.push(Block::Oneof(message, name));
            continue;
        }
        let Some(statement) = line.strip_suffix(';') else {
            return Err(at("expected `;`"));
        };
        match stack.last() {
            None => {
                if let Some(package) = statement.strip_prefix("package ") {
                    file.package = package.trim().to_string();
                } else if !(statement.starts_with("syntax ") || statement.starts_with("import ")) {
                    return Err(at("unexpected statement"));
                }
            }
            Some(Block::Message(message) | Block::Oneof(message, _)) => {
                let oneof = match stack.last() {
                    Some(Block::Oneof(_, oneof)) => Some(oneof.clone()),
                    _ => None,
                };
                let target = file
                    .messages
                    .get_mut(message)
                    .expect("opened with its block");
                if let Some(list) = statement.strip_prefix("reserved ") {
                    parse_reserved(
                        list,
                        &mut target.reserved_numbers,
                        &mut target.reserved_names,
                    )
                    .map_err(|problem| at(&problem))?;
                } else {
                    let (number, field) = parse_field(statement, oneof).map_err(|p| at(&p))?;
                    target.fields.insert(number, field);
                }
            }
            Some(Block::Service(name)) => {
                let (method, signature) = statement
                    .strip_prefix("rpc ")
                    .and_then(|rpc| rpc.split_once('('))
                    .ok_or_else(|| at("expected `rpc Name(…) returns (…)`"))?;
                file.services
                    .get_mut(name)
                    .expect("opened with its block")
                    .insert(method.trim().to_string(), format!("({}", signature.trim()));
            }
            Some(Block::Enum(name)) => {
                let target = file.enums.get_mut(name).expect("opened with its block");
                if let Some(list) = statement.strip_prefix("reserved ") {
                    parse_reserved(
                        list,
                        &mut target.reserved_numbers,
                        &mut target.reserved_names,
                    )
                    .map_err(|problem| at(&problem))?;
                } else {
                    let (name, number) = statement
                        .split_once(" = ")
                        .ok_or_else(|| at("expected `NAME = n`"))?;
                    let number: i32 = number.trim().parse().map_err(|_| at("bad number"))?;
                    if number != 0 {
                        target.values.insert(number, name.trim().to_string());
                    }
                }
            }
        }
    }
    if !stack.is_empty() {
        return Err("unterminated block at the end of the file".to_string());
    }
    Ok(file)
}

fn block_name(line: &str, keyword: &str) -> Option<String> {
    let rest = line.strip_prefix(keyword)?.strip_suffix('{')?;
    Some(rest.trim().to_string())
}

fn unquote(text: &str) -> Result<String, String> {
    let inner = text
        .trim()
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or("expected a quoted string")?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    Ok(out)
}

fn parse_reserved(
    list: &str,
    numbers: &mut BTreeSet<u32>,
    names: &mut BTreeSet<String>,
) -> Result<(), String> {
    for item in split_list(list) {
        if item.starts_with('"') {
            names.insert(unquote(item)?);
        } else {
            numbers.insert(item.parse().map_err(|_| "bad reserved number")?);
        }
    }
    Ok(())
}

/// Split at commas outside quotes.
fn split_list(list: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in list.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                items.push(list[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    items.push(list[start..].trim());
    items.retain(|item| !item.is_empty());
    items
}

/// `[label ]type name = n [json_name = "x"]`, the `;` already gone.
fn parse_field(statement: &str, oneof: Option<String>) -> Result<(u32, Field), String> {
    let (declaration, options) = statement
        .split_once(" [json_name = ")
        .ok_or("expected a json_name option")?;
    let json_name = unquote(options.strip_suffix(']').ok_or("expected `]`")?)?;
    let (declaration, number) = declaration.rsplit_once(" = ").ok_or("expected `= n`")?;
    let number: u32 = number.trim().parse().map_err(|_| "bad field number")?;
    let (ty, name) = declaration
        .trim()
        .rsplit_once(' ')
        .ok_or("expected a type")?;
    Ok((
        number,
        Field {
            name: name.to_string(),
            json_name,
            ty: ty.trim().to_string(),
            oneof,
        },
    ))
}

fn compare(old: &File, new: &File) -> Vec<String> {
    let mut problems = Vec::new();
    if old.package != new.package {
        problems.push(format!(
            "the package changed from `{}` to `{}`",
            old.package, new.package
        ));
    }
    for (name, old_message) in &old.messages {
        match new.messages.get(name) {
            None => problems.push(format!("message {name} was removed")),
            Some(new_message) => compare_message(name, old_message, new_message, &mut problems),
        }
    }
    for (name, old_enum) in &old.enums {
        match new.enums.get(name) {
            None => problems.push(format!("enum {name} was removed")),
            Some(new_enum) => compare_enum(name, old_enum, new_enum, &mut problems),
        }
    }
    for (name, old_methods) in &old.services {
        let Some(new_methods) = new.services.get(name) else {
            problems.push(format!("service {name} was removed"));
            continue;
        };
        for (method, signature) in old_methods {
            match new_methods.get(method) {
                None => problems.push(format!("method {name}.{method} was removed")),
                Some(now) if now != signature => problems.push(format!(
                    "method {name}.{method} changed from `{signature}` to `{now}`"
                )),
                Some(_) => {}
            }
        }
    }
    problems
}

fn compare_message(name: &str, old: &Message, new: &Message, problems: &mut Vec<String>) {
    for (number, field) in &old.fields {
        let Some(now) = new.fields.get(number) else {
            if let Some((moved_to, _)) = new.fields.iter().find(|(_, f)| f.name == field.name) {
                problems.push(format!(
                    "{name}.{} moved from field {number} to {moved_to}",
                    field.name
                ));
            } else {
                // Both, as `buf breaking` asks: the number for the binary format, the
                // name for JSON, where a new field under the old name would be misread.
                if !new.reserved_numbers.contains(number) {
                    problems.push(format!(
                        "{name}.{} (field {number}) was removed without reserving {number}",
                        field.name
                    ));
                }
                if !new.reserved_names.contains(&field.name) {
                    problems.push(format!(
                        "{name}.{} (field {number}) was removed without reserving the name \"{}\"",
                        field.name, field.name
                    ));
                }
            }
            continue;
        };
        let at = format!("{name}.{} (field {number})", field.name);
        if now.ty != field.ty {
            problems.push(format!(
                "{at} changed type from `{}` to `{}`",
                field.ty, now.ty
            ));
        }
        if now.name != field.name {
            problems.push(format!("{at} was renamed to {}", now.name));
        }
        if now.json_name != field.json_name {
            problems.push(format!(
                "{at} changed its JSON name from \"{}\" to \"{}\"",
                field.json_name, now.json_name
            ));
        }
        if now.oneof != field.oneof {
            problems.push(format!("{at} moved into or out of a oneof"));
        }
    }
    for number in &old.reserved_numbers {
        if let Some(field) = new.fields.get(number) {
            problems.push(format!(
                "{name}.{} reuses the reserved field number {number}",
                field.name
            ));
        } else if !new.reserved_numbers.contains(number) {
            problems.push(format!("{name} no longer reserves field number {number}"));
        }
    }
    for reserved in &old.reserved_names {
        if new.fields.values().any(|field| &field.name == reserved) {
            problems.push(format!(
                "{name} reuses the reserved field name \"{reserved}\""
            ));
        } else if !new.reserved_names.contains(reserved) {
            problems.push(format!("{name} no longer reserves the name \"{reserved}\""));
        }
    }
}

fn compare_enum(name: &str, old: &Enum, new: &Enum, problems: &mut Vec<String>) {
    for (number, value) in &old.values {
        match new.values.get(number) {
            Some(now) if now == value => {}
            Some(now) => problems.push(format!(
                "enum {name} value {number} changed from {value} to {now}"
            )),
            None => {
                if !new.reserved_numbers.contains(&(*number as u32)) {
                    problems.push(format!(
                        "enum {name} value {value} ({number}) was removed without reserving {number}"
                    ));
                }
                if !new.reserved_names.contains(value) {
                    problems.push(format!(
                        "enum {name} value {value} ({number}) was removed without reserving the \
                         name \"{value}\""
                    ));
                }
            }
        }
    }
    for number in &old.reserved_numbers {
        if let Some(value) = new.values.get(&(*number as i32)) {
            problems.push(format!(
                "enum {name} value {value} reuses the reserved number {number}"
            ));
        } else if !new.reserved_numbers.contains(number) {
            problems.push(format!("enum {name} no longer reserves number {number}"));
        }
    }
    for reserved in &old.reserved_names {
        if new.values.values().any(|value| value == reserved) {
            problems.push(format!(
                "enum {name} reuses the reserved name \"{reserved}\""
            ));
        } else if !new.reserved_names.contains(reserved) {
            problems.push(format!(
                "enum {name} no longer reserves the name \"{reserved}\""
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_split_outside_quotes() {
        assert_eq!(split_list(r#"1, 2,3"#), vec!["1", "2", "3"]);
        assert_eq!(
            split_list(r#""a,b", "c\"d""#),
            vec![r#""a,b""#, r#""c\"d""#]
        );
    }

    #[test]
    fn fields_parse_with_labels_maps_and_escapes() {
        let (number, field) = parse_field(
            r#"map<string, int64> counts = 4 [json_name = "co\"unts"]"#,
            None,
        )
        .unwrap();
        assert_eq!(number, 4);
        assert_eq!(field.ty, "map<string, int64>");
        assert_eq!(field.name, "counts");
        assert_eq!(field.json_name, "co\"unts");

        let (_, field) =
            parse_field(r#"optional int64 count = 2 [json_name = "count"]"#, None).unwrap();
        assert_eq!(field.ty, "optional int64");
    }

    #[test]
    fn an_unreadable_file_says_where() {
        let problem = parse("syntax = \"proto3\";\nmessage A {\n  what\n}\n").unwrap_err();
        assert!(problem.starts_with("line 3"), "{problem}");
    }

    use crate::proto::descriptor::{FieldDescriptor, MethodDescriptor, Scalar};

    static ID_FIELDS: [FieldDescriptor; 1] = [FieldDescriptor {
        name: "id",
        json_name: "id",
        number: 1,
        label: Label::Singular,
        ty: FieldType::Scalar(Scalar::String),
        doc: &[],
    }];
    static NOTE_ID: MessageDescriptor = MessageDescriptor {
        name: "NoteId",
        doc: &[],
        fields: &ID_FIELDS,
        oneof: None,
        reserved_numbers: &[],
        reserved_names: &[],
    };
    static NOTE: MessageDescriptor = MessageDescriptor {
        name: "Note",
        doc: &[],
        fields: &ID_FIELDS,
        oneof: None,
        reserved_numbers: &[],
        reserved_names: &[],
    };

    fn method(name: &str, output: &'static MessageDescriptor, stream: bool) -> MethodDescriptor {
        MethodDescriptor {
            name: name.to_string(),
            input: &NOTE_ID,
            output,
            client_streaming: false,
            server_streaming: stream,
        }
    }

    fn contract(methods: Vec<MethodDescriptor>) -> ProtoContract {
        let mut contract = ProtoContract::new("notes.v1");
        contract.add_message(&NOTE_ID);
        contract.add_message(&NOTE);
        contract.service(ServiceDescriptor {
            name: "notes.v1.Notes".to_string(),
            doc: vec!["Notes over gRPC.".to_string()],
            methods,
        })
    }

    #[test]
    fn services_render_with_their_methods_sorted_and_streams_marked() {
        let rendered = contract(vec![
            method("Watch", &NOTE, true),
            method("Get", &NOTE, false),
        ])
        .render();
        assert!(
            rendered.ends_with(
                "\n// Notes over gRPC.\nservice Notes {\n  \
                 rpc Get(NoteId) returns (Note);\n  \
                 rpc Watch(NoteId) returns (stream Note);\n}\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn removing_or_changing_a_method_breaks_and_adding_one_does_not() {
        let committed = contract(vec![
            method("Get", &NOTE, false),
            method("Watch", &NOTE, true),
        ])
        .render();
        let added = contract(vec![
            method("Get", &NOTE, false),
            method("Watch", &NOTE, true),
            method("Peek", &NOTE_ID, false),
        ]);
        assert_eq!(added.check_compatible(&committed), Ok(()));

        let changed = contract(vec![
            method("Get", &NOTE_ID, false),
            method("Watch", &NOTE, false),
        ]);
        let problems = changed.check_compatible(&committed).unwrap_err().problems;
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].contains("Notes.Get changed"), "{problems:?}");

        let removed = contract(vec![method("Get", &NOTE, false)]);
        let problems = removed.check_compatible(&committed).unwrap_err().problems;
        assert_eq!(problems, ["method Notes.Watch was removed"]);

        let mut gone = ProtoContract::new("notes.v1");
        gone.add_message(&NOTE_ID);
        gone.add_message(&NOTE);
        let problems = gone.check_compatible(&committed).unwrap_err().problems;
        assert_eq!(problems, ["service Notes was removed"]);
    }

    #[test]
    fn a_service_outside_the_package_or_with_unregistered_types_is_refused() {
        let mut only_ids = ProtoContract::new("notes.v1");
        only_ids.add_message(&NOTE_ID);
        let service = |name: &str, methods| ServiceDescriptor {
            name: name.to_string(),
            doc: Vec::new(),
            methods,
        };
        let error = only_ids
            .clone()
            .try_service(service("other.v1.Notes", vec![]))
            .unwrap_err();
        assert!(error.to_string().contains("not in the contract's package"));
        let error = only_ids
            .clone()
            .try_service(service("notes.v1.Notes", vec![method("Get", &NOTE, false)]))
            .unwrap_err();
        assert!(
            error.to_string().contains("response type `Note`"),
            "{error}"
        );
        let error = contract(vec![])
            .try_service(service(
                "notes.v1.Other",
                vec![method("Get", &NOTE, false), method("Get", &NOTE, false)],
            ))
            .unwrap_err();
        assert!(error.to_string().contains("twice"), "{error}");
        let error = contract(vec![])
            .try_service(service("notes.v1.Notes", vec![]))
            .unwrap_err();
        assert!(error.to_string().contains("registered twice"), "{error}");
    }
}
