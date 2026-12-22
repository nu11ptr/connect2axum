use std::collections::HashMap;

use flexstr::{SharedStr, ToOwnedFlexStr as _};
use uni_error::UniError;

use crate::error::{CodegenErrKind, CodegenResult};
use crate::internal::ir::{
    CommentSet, DescriptorIr, Field, FieldKind, FieldLabel, HttpBinding, HttpBody, Message, Method,
    ProtoFile, resolve_field_path,
};
use crate::internal::options::CodegenOptions;
use crate::internal::resolver::{RustPath, TypeResolver};

const GOOGLE_EMPTY: &str = "google.protobuf.Empty";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileShapes {
    pub request_shapes: Vec<RequestShape>,
    pub generated_dtos: Vec<GeneratedDto>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestShape {
    pub method: SharedStr,
    pub request_type: RustPath,
    pub request_view_type: RustPath,
    pub path_fields: Vec<PathField>,
    pub query_shape: Option<RequestPartShape>,
    pub body_shape: Option<RequestPartShape>,
    pub reconstruction: RequestReconstruction,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShapeField {
    pub field: Field,
    pub rust_type: RustPath,
    /// The value type of a `map` field.
    pub map_value: Option<FieldKind>,
}

/// A path variable bound to a field of the request message. Nested variables
/// (`a.b.c`) are applied to the request after it is built from the other parts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathField {
    /// Field names from the request message down to the bound field.
    pub segments: Vec<SharedStr>,
    pub field: ShapeField,
    pub slot: FieldSlot,
    /// True when a message above the bound field is itself a oneof member.
    pub inside_oneof: bool,
}

impl PathField {
    pub fn is_nested(&self) -> bool {
        self.segments.len() > 1
    }
}

/// Where Buffa's generated message struct keeps a field.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FieldSlot {
    /// A struct field of the field's own type.
    Plain,
    /// A struct field of type `Option<T>`: a proto3 `optional` scalar or enum.
    Optional,
    /// A variant of the enum held by the oneof's struct field.
    Oneof { name: SharedStr, variant: RustPath },
}

impl FieldSlot {
    /// The proto name of the struct field that holds `field_name`.
    pub fn struct_field<'a>(&'a self, field_name: &'a str) -> &'a str {
        match self {
            Self::Plain | Self::Optional => field_name,
            Self::Oneof { name, .. } => name.as_ref(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestPartShape {
    VerbatimRequest {
        rust_type: RustPath,
    },
    ExistingMessage {
        field: ShapeField,
        rust_type: RustPath,
    },
    GeneratedDto {
        name: SharedStr,
        rust_type: RustPath,
        fields: Vec<ShapeField>,
        bare: bool,
    },
    /// Some fields of the request, read as the whole request message because a
    /// generated DTO cannot hold one of them. Other fields are ignored.
    PartialRequest {
        rust_type: RustPath,
        fields: Vec<ShapeField>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestReconstruction {
    Empty,
    VerbatimBody,
    VerbatimQuery,
    FromParts { fields: Vec<FieldAssignment> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldAssignment {
    pub field: SharedStr,
    pub slot: FieldSlot,
    pub source: FieldSource,
    /// Singular message fields are stored in Buffa's `MessageField` wrapper.
    pub singular_message: bool,
}

/// Ordered by precedence, for oneofs whose members have different sources.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum FieldSource {
    Path,
    Body,
    Query,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedDto {
    pub kind: GeneratedDtoKind,
    pub name: SharedStr,
    pub rust_type: RustPath,
    pub source_message: SharedStr,
    pub comments: CommentSet,
    pub fields: Vec<ShapeField>,
    /// True when the JSON is the value of the only field, not an object that
    /// holds the field.
    pub bare: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum GeneratedDtoKind {
    Body,
    Query,
}

impl GeneratedDtoKind {
    fn suffix(self, options: &CodegenOptions) -> &str {
        match self {
            Self::Body => options.body_message_suffix.as_ref(),
            Self::Query => options.query_message_suffix.as_ref(),
        }
    }
}

pub fn plan_file_shapes(
    ir: &DescriptorIr,
    proto_file: &ProtoFile,
    options: &CodegenOptions,
) -> CodegenResult<FileShapes> {
    let resolver = TypeResolver::new(ir, options);
    let mut planner = RequestPlanner::new(ir, &resolver, options);
    let mut request_shapes = Vec::new();

    for service in &proto_file.services {
        for method in &service.methods {
            if method.http.is_some() {
                request_shapes.push(planner.plan_method(method)?);
            }
        }
    }

    Ok(FileShapes {
        request_shapes,
        generated_dtos: planner.generated_dtos,
    })
}

struct RequestPlanner<'a> {
    ir: &'a DescriptorIr,
    resolver: &'a TypeResolver<'a>,
    options: &'a CodegenOptions,
    generated_dtos: Vec<GeneratedDto>,
    dto_registry: HashMap<(GeneratedDtoKind, SharedStr), Vec<GeneratedDto>>,
}

impl<'a> RequestPlanner<'a> {
    fn new(
        ir: &'a DescriptorIr,
        resolver: &'a TypeResolver<'a>,
        options: &'a CodegenOptions,
    ) -> Self {
        Self {
            ir,
            resolver,
            options,
            generated_dtos: Vec::new(),
            dto_registry: HashMap::new(),
        }
    }

    fn plan_method(&mut self, method: &Method) -> CodegenResult<RequestShape> {
        let binding = method.http.as_ref().ok_or_else(|| {
            UniError::from_kind_context(
                CodegenErrKind::InvalidHttpAnnotation,
                format!("method {} has no HTTP binding", method.full_name.as_ref()),
            )
        })?;
        let request_message = self.request_message(method)?;
        let request_type = self
            .resolver
            .owned_message_type(method.input_type.as_ref())?;
        let request_view_type = self
            .resolver
            .view_message_type(method.input_type.as_ref())?;
        let mut work = RequestWork::new(request_message.clone());

        let path_fields = self.take_path_fields(&mut work, binding)?;
        let body_shape = self.plan_body(&mut work, binding)?;
        let query_shape = self.plan_query(&mut work)?;
        let reconstruction = self.reconstruction_for(
            &request_message,
            binding,
            &path_fields,
            &body_shape,
            &query_shape,
        )?;
        validate_streaming_shape(method, binding, &path_fields, &query_shape, &body_shape)?;

        Ok(RequestShape {
            method: method.full_name.clone(),
            request_type,
            request_view_type,
            path_fields,
            query_shape,
            body_shape,
            reconstruction,
        })
    }

    fn request_message(&self, method: &Method) -> CodegenResult<Message> {
        if method.input_type.as_ref() == GOOGLE_EMPTY {
            return Ok(Message {
                name: "Empty".into(),
                full_name: GOOGLE_EMPTY.into(),
                comments: CommentSet::default(),
                fields: Vec::new(),
                messages: Vec::new(),
                ..Default::default()
            });
        }

        self.ir
            .message(method.input_type.as_ref())
            .cloned()
            .ok_or_else(|| {
                UniError::from_kind_context(
                    CodegenErrKind::RequestMessageNotFound,
                    format!(
                        "request message {} for {} was not found",
                        method.input_type.as_ref(),
                        method.full_name.as_ref()
                    ),
                )
            })
    }

    fn take_path_fields(
        &self,
        work: &mut RequestWork,
        binding: &HttpBinding,
    ) -> CodegenResult<Vec<PathField>> {
        binding
            .path_variables
            .iter()
            .map(|path_variable| {
                let segments = path_variable
                    .split('.')
                    .map(|segment| segment.to_owned_opt())
                    .collect();
                if path_variable.contains('.') {
                    // The top-level field stays in `work`; the rest of it still
                    // comes from the body or query.
                    let path = resolve_field_path(&work.message, path_variable, |name| {
                        self.ir.message(name)
                    })?;
                    let (field, parents) = path
                        .split_last()
                        .expect("field paths have at least one segment");
                    let owner = match parents.last().map(|parent| &parent.kind) {
                        Some(FieldKind::Message(name) | FieldKind::Group(name)) => {
                            self.ir.message(name.as_ref())
                        }
                        _ => None,
                    }
                    .unwrap_or(&work.message);
                    return Ok(PathField {
                        segments,
                        slot: self.field_slot(owner, field)?,
                        inside_oneof: parents.iter().any(|parent| parent.oneof.is_some()),
                        field: self.shape_field((*field).clone())?,
                    });
                }
                let field = work.remove_field(path_variable.as_ref()).ok_or_else(|| {
                    UniError::from_kind_context(
                        CodegenErrKind::PathFieldNotFound,
                        format!(
                            "path field not found: {} on request message {}",
                            path_variable.as_ref(),
                            work.message.full_name.as_ref()
                        ),
                    )
                })?;
                Ok(PathField {
                    segments,
                    slot: self.field_slot(&work.message, &field)?,
                    inside_oneof: false,
                    field: self.shape_field(field)?,
                })
            })
            .collect()
    }

    fn plan_body(
        &mut self,
        work: &mut RequestWork,
        binding: &HttpBinding,
    ) -> CodegenResult<Option<RequestPartShape>> {
        match &binding.body {
            HttpBody::None => Ok(None),
            HttpBody::Wildcard => {
                if work.is_intact() {
                    work.remove_all_fields();
                    Ok(Some(RequestPartShape::VerbatimRequest {
                        rust_type: self
                            .resolver
                            .owned_message_type(work.message.full_name.as_ref())?,
                    }))
                } else {
                    let fields = self.shape_fields(work.remove_all_fields())?;
                    Ok(Some(self.fields_part(
                        GeneratedDtoKind::Body,
                        &work.message,
                        fields,
                    )?))
                }
            }
            HttpBody::Field(body_field) => {
                let intact_single_field = work.intact_single_field();
                let field = work.remove_field(body_field.as_ref()).ok_or_else(|| {
                    UniError::from_kind_context(
                        CodegenErrKind::BodyFieldNotFound,
                        format!(
                            "body field not found: {} on request message {}",
                            body_field.as_ref(),
                            work.message.full_name.as_ref()
                        ),
                    )
                })?;

                if let FieldKind::Message(type_name) = field.kind.clone() {
                    let repeated = field.label == Some(FieldLabel::Repeated);
                    let shape_field = self.shape_field(field)?;
                    if repeated {
                        return Ok(Some(self.generated_dto_part(
                            GeneratedDtoKind::Body,
                            &work.message,
                            vec![shape_field],
                            true,
                        )));
                    }
                    return Ok(Some(RequestPartShape::ExistingMessage {
                        rust_type: self.resolver.owned_message_type(type_name.as_ref())?,
                        field: shape_field,
                    }));
                }

                if intact_single_field {
                    Ok(Some(RequestPartShape::VerbatimRequest {
                        rust_type: self
                            .resolver
                            .owned_message_type(work.message.full_name.as_ref())?,
                    }))
                } else {
                    let fields = vec![self.shape_field(field)?];
                    Ok(Some(self.fields_part(
                        GeneratedDtoKind::Body,
                        &work.message,
                        fields,
                    )?))
                }
            }
        }
    }

    fn plan_query(&mut self, work: &mut RequestWork) -> CodegenResult<Option<RequestPartShape>> {
        if work.is_empty() {
            Ok(None)
        } else if work.is_intact() {
            Ok(Some(RequestPartShape::VerbatimRequest {
                rust_type: self
                    .resolver
                    .owned_message_type(work.message.full_name.as_ref())?,
            }))
        } else {
            let fields = self.shape_fields(work.remove_all_fields())?;
            Ok(Some(self.fields_part(
                GeneratedDtoKind::Query,
                &work.message,
                fields,
            )?))
        }
    }

    fn fields_part(
        &mut self,
        kind: GeneratedDtoKind,
        source_message: &Message,
        fields: Vec<ShapeField>,
    ) -> CodegenResult<RequestPartShape> {
        if !fields.iter().all(|field| self.fits_dto(&field.field)) {
            return Ok(RequestPartShape::PartialRequest {
                rust_type: self
                    .resolver
                    .owned_message_type(source_message.full_name.as_ref())?,
                fields,
            });
        }

        Ok(self.generated_dto_part(kind, source_message, fields, false))
    }

    fn generated_dto_part(
        &mut self,
        kind: GeneratedDtoKind,
        source_message: &Message,
        fields: Vec<ShapeField>,
        bare: bool,
    ) -> RequestPartShape {
        let dto = self.get_or_create_dto(kind, source_message, fields, bare);
        RequestPartShape::GeneratedDto {
            name: dto.name.clone(),
            rust_type: dto.rust_type.clone(),
            fields: dto.fields.clone(),
            bare,
        }
    }

    /// Returns whether a generated DTO field has the type Buffa gives `field`.
    /// It does not for `optional` scalars, oneof members and maps, nor for
    /// `bytes`, whose type depends on Buffa's options.
    fn fits_dto(&self, field: &Field) -> bool {
        self.map_key_value(field).is_none()
            && field.oneof.is_none()
            && field.kind != FieldKind::Bytes
            && !is_optional_scalar(field)
    }

    /// The key and value fields of a `map` field.
    fn map_key_value(&self, field: &Field) -> Option<(&'a Field, &'a Field)> {
        match &field.kind {
            FieldKind::Message(name) => self.ir.message(name.as_ref())?.map_key_value(),
            _ => None,
        }
    }

    fn field_slot(&self, message: &Message, field: &Field) -> CodegenResult<FieldSlot> {
        if is_optional_scalar(field) {
            return Ok(FieldSlot::Optional);
        }
        let Some(oneof) = field.oneof.and_then(|index| message.oneofs.get(index)) else {
            return Ok(FieldSlot::Plain);
        };
        Ok(FieldSlot::Oneof {
            name: oneof.name.clone(),
            variant: self.resolver.oneof_variant(
                message.full_name.as_ref(),
                oneof.name.as_ref(),
                field.name.as_ref(),
            )?,
        })
    }

    fn get_or_create_dto(
        &mut self,
        kind: GeneratedDtoKind,
        source_message: &Message,
        fields: Vec<ShapeField>,
        bare: bool,
    ) -> GeneratedDto {
        let registry_key = (kind, source_message.full_name.clone());
        let messages = self.dto_registry.entry(registry_key).or_default();

        if let Some(existing) = messages
            .iter()
            .find(|dto| dto.bare == bare && same_shape_fields(&dto.fields, &fields))
        {
            return existing.clone();
        }

        let name = generated_dto_name(kind, source_message, messages.len(), self.options);
        let dto = GeneratedDto {
            kind,
            rust_type: RustPath::new(name.as_ref()),
            name,
            source_message: source_message.full_name.clone(),
            comments: source_message.comments.clone(),
            fields,
            bare,
        };
        messages.push(dto.clone());
        self.generated_dtos.push(dto.clone());
        dto
    }

    fn shape_field(&self, field: Field) -> CodegenResult<ShapeField> {
        let map = self.map_key_value(&field);
        let rust_type = match map {
            Some((key, value)) => self.resolver.map_rust_type(key, value)?,
            None => self.resolver.field_rust_type(&field)?,
        };
        Ok(ShapeField {
            field,
            rust_type,
            map_value: map.map(|(_, value)| value.kind.clone()),
        })
    }

    fn shape_fields(&self, fields: Vec<Field>) -> CodegenResult<Vec<ShapeField>> {
        fields
            .into_iter()
            .map(|field| self.shape_field(field))
            .collect()
    }

    fn reconstruction_for(
        &self,
        request_message: &Message,
        binding: &HttpBinding,
        path_fields: &[PathField],
        body_shape: &Option<RequestPartShape>,
        query_shape: &Option<RequestPartShape>,
    ) -> CodegenResult<RequestReconstruction> {
        if request_message.fields.is_empty() {
            return Ok(RequestReconstruction::Empty);
        }

        if path_fields.iter().all(PathField::is_nested) {
            if matches!(body_shape, Some(RequestPartShape::VerbatimRequest { .. })) {
                return Ok(RequestReconstruction::VerbatimBody);
            }
            if matches!(query_shape, Some(RequestPartShape::VerbatimRequest { .. })) {
                return Ok(RequestReconstruction::VerbatimQuery);
            }
        }

        let fields = request_message
            .fields
            .iter()
            .filter(|field| {
                // The members of a oneof share one struct field, so only one
                // of them is assigned: the first with the best source.
                field.oneof.is_none()
                    || request_message
                        .fields
                        .iter()
                        .filter(|member| member.oneof == field.oneof)
                        .min_by_key(|member| field_source(member, binding))
                        .is_some_and(|member| member.name == field.name)
            })
            .map(|field| {
                Ok(FieldAssignment {
                    field: field.name.clone(),
                    slot: self.field_slot(request_message, field)?,
                    source: field_source(field, binding),
                    singular_message: field.label != Some(FieldLabel::Repeated)
                        && matches!(field.kind, FieldKind::Message(_) | FieldKind::Group(_)),
                })
            })
            .collect::<CodegenResult<Vec<_>>>()?;

        Ok(RequestReconstruction::FromParts { fields })
    }
}

/// Message fields are never `Option`: Buffa's `MessageField` tracks presence.
fn is_optional_scalar(field: &Field) -> bool {
    field.proto3_optional && !matches!(field.kind, FieldKind::Message(_) | FieldKind::Group(_))
}

fn validate_streaming_shape(
    method: &Method,
    binding: &HttpBinding,
    path_fields: &[PathField],
    query_shape: &Option<RequestPartShape>,
    body_shape: &Option<RequestPartShape>,
) -> CodegenResult<()> {
    if !method.client_streaming {
        return Ok(());
    }

    if !path_fields.is_empty() {
        return Err(UniError::from_kind_context(
            CodegenErrKind::UnsupportedHttpRule,
            format!(
                "client or bidi streaming REST method {} cannot bind path parameters",
                method.full_name.as_ref()
            ),
        ));
    }

    if query_shape.is_some() {
        return Err(UniError::from_kind_context(
            CodegenErrKind::UnsupportedHttpRule,
            format!(
                "client or bidi streaming REST method {} cannot bind query parameters",
                method.full_name.as_ref()
            ),
        ));
    }

    if !matches!(binding.body, HttpBody::Wildcard) {
        return Err(UniError::from_kind_context(
            CodegenErrKind::UnsupportedHttpRule,
            format!(
                "client or bidi streaming REST method {} must use body: \"*\"",
                method.full_name.as_ref()
            ),
        ));
    }

    if !matches!(body_shape, Some(RequestPartShape::VerbatimRequest { .. })) {
        return Err(UniError::from_kind_context(
            CodegenErrKind::UnsupportedHttpRule,
            format!(
                "client or bidi streaming REST method {} must stream complete request messages",
                method.full_name.as_ref()
            ),
        ));
    }

    Ok(())
}

#[derive(Clone)]
struct RequestWork {
    message: Message,
    fields: Vec<Field>,
    original_field_count: usize,
}

impl RequestWork {
    fn new(message: Message) -> Self {
        let original_field_count = message.fields.len();
        let fields = message.fields.clone();
        Self {
            message,
            fields,
            original_field_count,
        }
    }

    /// Takes a field. The other members of its oneof go with it, since only
    /// one of them can be set.
    fn remove_field(&mut self, name: &str) -> Option<Field> {
        let index = self
            .fields
            .iter()
            .position(|field| field.name.as_ref() == name)?;
        let removed = self.fields.remove(index);
        if removed.oneof.is_some() {
            self.fields.retain(|field| field.oneof != removed.oneof);
        }
        Some(removed)
    }

    fn remove_all_fields(&mut self) -> Vec<Field> {
        std::mem::take(&mut self.fields)
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    fn is_intact(&self) -> bool {
        self.fields.len() == self.original_field_count
    }

    fn intact_single_field(&self) -> bool {
        self.is_intact() && self.original_field_count == 1
    }
}

fn field_source(field: &Field, binding: &HttpBinding) -> FieldSource {
    if binding
        .path_variables
        .iter()
        .any(|path_field| path_field.as_ref() == field.name.as_ref())
    {
        FieldSource::Path
    } else if match &binding.body {
        HttpBody::Wildcard => true,
        HttpBody::Field(body_field) => body_field.as_ref() == field.name.as_ref(),
        HttpBody::None => false,
    } {
        FieldSource::Body
    } else {
        FieldSource::Query
    }
}

fn generated_dto_name(
    kind: GeneratedDtoKind,
    source_message: &Message,
    existing_count: usize,
    options: &CodegenOptions,
) -> SharedStr {
    let ordinal = if existing_count == 0 {
        String::new()
    } else {
        (existing_count + 1).to_string()
    };
    format!(
        "{}{}{}{}",
        source_message.name.as_ref(),
        kind.suffix(options),
        ordinal,
        options.type_suffix.as_ref()
    )
    .to_owned_opt()
}

fn same_shape_fields(left: &[ShapeField], right: &[ShapeField]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.field == right.field && left.rust_type == right.rust_type)
}

#[cfg(test)]
mod tests {
    use buffa::encoding::{Tag, WireType};
    use buffa::{MessageField, UnknownField, UnknownFieldData};
    use connectrpc_codegen::codegen::descriptor::{
        DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorProto,
        MessageOptions, MethodDescriptorProto, MethodOptions, OneofDescriptorProto,
        ServiceDescriptorProto,
        field_descriptor_proto::{Label, Type},
    };

    use super::{
        FieldSlot, FieldSource, FileShapes, RequestPartShape, RequestReconstruction,
        plan_file_shapes,
    };
    use crate::CodeGeneratorRequest;
    use crate::error::CodegenResult;
    use crate::internal::http::HTTP_EXTENSION_NUMBER;
    use crate::internal::ir::build_ir;
    use crate::internal::options::CodegenOptions;

    #[test]
    fn partitions_test_request_like_the_old_http_parser() {
        let ir = build_ir(&request(vec![test_file(vec![method(
            "DoTest",
            ".test.v1.TestRequest",
            http_rule(4, "/test/{data}/testing/{test_type}", Some("tester")),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();
        let shape = &shapes.request_shapes[0];

        assert_eq!(
            shape
                .path_fields
                .iter()
                .map(|field| field.field.field.name.as_ref())
                .collect::<Vec<_>>(),
            vec!["data", "test_type"]
        );
        assert!(matches!(
            &shape.body_shape,
            Some(RequestPartShape::ExistingMessage { field, rust_type })
                if field.field.name.as_ref() == "tester"
                    && rust_type.as_str() == "crate::proto::test::v1::Nested"
        ));
        assert!(shape.query_shape.is_none());
        assert!(matches!(
            &shape.reconstruction,
            RequestReconstruction::FromParts { fields }
                if fields.iter().map(|field| field.source).collect::<Vec<_>>()
                    == vec![FieldSource::Path, FieldSource::Path, FieldSource::Body]
        ));
    }

    #[test]
    fn nested_path_fields_leave_the_parent_message_to_the_body() {
        let ir = build_ir(&request(vec![test_file(vec![method(
            "PatchNested",
            ".test.v1.TestRequest",
            http_rule(6, "/test/{tester.data}", Some("*")),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();
        let shape = &shapes.request_shapes[0];

        assert_eq!(
            shape.path_fields[0]
                .segments
                .iter()
                .map(|segment| segment.as_ref())
                .collect::<Vec<_>>(),
            vec!["tester", "data"]
        );
        assert_eq!(
            shape.path_fields[0].field.rust_type.as_str(),
            "::std::string::String"
        );
        assert!(matches!(
            &shape.body_shape,
            Some(RequestPartShape::VerbatimRequest { .. })
        ));
        assert_eq!(shape.reconstruction, RequestReconstruction::VerbatimBody);
    }

    #[test]
    fn nested_path_fields_must_resolve_through_singular_messages() {
        for path in ["/test/{tester.missing}", "/test/{data.length}"] {
            let result = build_ir(&request(vec![test_file(vec![method(
                "GetNested",
                ".test.v1.TestRequest",
                http_rule(2, path, None),
            )])]));

            assert!(result.is_err(), "{path}");
        }
    }

    #[test]
    fn generated_dto_names_are_deduplicated_by_kind_and_field_set() {
        let ir = build_ir(&request(vec![test_file(vec![
            method(
                "PatchOne",
                ".test.v1.TestRequest",
                http_rule(6, "/test/{data}", Some("*")),
            ),
            method(
                "PatchTwo",
                ".test.v1.TestRequest",
                http_rule(6, "/test/{data}", Some("*")),
            ),
            method(
                "PatchThree",
                ".test.v1.TestRequest",
                http_rule(6, "/test/{test_type}", Some("*")),
            ),
        ])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert_eq!(
            shapes
                .generated_dtos
                .iter()
                .map(|dto| dto.name.as_ref())
                .collect::<Vec<_>>(),
            vec!["TestRequestBody__", "TestRequestBody2__"]
        );
        assert_eq!(
            generated_body_name(&shapes.request_shapes[0]),
            generated_body_name(&shapes.request_shapes[1])
        );
        assert_ne!(
            generated_body_name(&shapes.request_shapes[0]),
            generated_body_name(&shapes.request_shapes[2])
        );
    }

    #[test]
    fn scalar_body_field_uses_generated_dto_unless_it_is_the_whole_request() {
        let ir = build_ir(&request(vec![test_file(vec![method(
            "PostScalar",
            ".test.v1.TestRequest",
            http_rule(4, "/test/{data}", Some("test_type")),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].body_shape,
            Some(RequestPartShape::GeneratedDto { name, fields, .. })
                if name.as_ref() == "TestRequestBody__"
                    && fields.iter().map(|field| field.field.name.as_ref()).collect::<Vec<_>>()
                        == vec!["test_type"]
        ));
    }

    #[test]
    fn scalar_body_field_uses_original_request_when_it_is_the_entire_request() {
        let ir = build_ir(&request(vec![single_field_file(vec![method(
            "PostName",
            ".test.v1.NameRequest",
            http_rule(4, "/test", Some("name")),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].body_shape,
            Some(RequestPartShape::VerbatimRequest { rust_type })
                if rust_type.as_str() == "crate::proto::test::v1::NameRequest"
        ));
        assert_eq!(
            shapes.request_shapes[0].reconstruction,
            RequestReconstruction::VerbatimBody
        );
    }

    #[test]
    fn repeated_message_and_map_body_fields_are_read_bare() {
        let mut rows = field("rows", 2, Type::TYPE_MESSAGE, Some(".test.v1.Nested"));
        rows.label = Some(Label::LABEL_REPEATED);
        let mut labels = field(
            "labels",
            2,
            Type::TYPE_MESSAGE,
            Some(".test.v1.LabelsEntry"),
        );
        labels.label = Some(Label::LABEL_REPEATED);

        for (field, rust_type) in [
            (rows, "::std::vec::Vec<crate::proto::test::v1::Nested>"),
            (
                labels,
                "::buffa::__private::HashMap<::std::string::String, ::std::string::String>",
            ),
        ] {
            let name = field.name.clone().unwrap();
            let shapes = extra_field_shapes(field, "/test/{data}", &name).unwrap();

            assert!(
                matches!(
                    &shapes.request_shapes[0].body_shape,
                    Some(RequestPartShape::GeneratedDto { fields, bare: true, .. })
                        if fields.len() == 1 && fields[0].rust_type.as_str() == rust_type
                ),
                "{name}"
            );
            assert!(shapes.request_shapes[0].query_shape.is_none());
        }
    }

    #[test]
    fn body_wildcard_uses_original_request_without_query_fields() {
        let ir = build_ir(&request(vec![test_file(vec![method(
            "PatchAll",
            ".test.v1.TestRequest",
            http_rule(6, "/test", Some("*")),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].body_shape,
            Some(RequestPartShape::VerbatimRequest { rust_type })
                if rust_type.as_str() == "crate::proto::test::v1::TestRequest"
        ));
        assert!(shapes.request_shapes[0].query_shape.is_none());
        assert_eq!(
            shapes.request_shapes[0].reconstruction,
            RequestReconstruction::VerbatimBody
        );
    }

    #[test]
    fn no_body_leaves_remaining_fields_as_query_dto() {
        let ir = build_ir(&request(vec![test_file(vec![method(
            "GetOne",
            ".test.v1.TestRequest",
            http_rule(2, "/test/{data}", None),
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].query_shape,
            Some(RequestPartShape::GeneratedDto { name, fields, .. })
                if name.as_ref() == "TestRequestQuery__"
                    && fields.iter().map(|field| field.field.name.as_ref()).collect::<Vec<_>>()
                        == vec!["test_type", "tester"]
        ));
    }

    #[test]
    fn fields_a_dto_cannot_hold_are_read_as_the_request_message() {
        let mut optional = field("maybe", 2, Type::TYPE_BOOL, None);
        optional.proto3_optional = Some(true);
        optional.oneof_index = Some(0);
        let mut member = field("choice", 2, Type::TYPE_STRING, None);
        member.oneof_index = Some(0);
        let mut map = field(
            "labels",
            2,
            Type::TYPE_MESSAGE,
            Some(".test.v1.LabelsEntry"),
        );
        map.label = Some(Label::LABEL_REPEATED);

        let bytes = field("raw", 2, Type::TYPE_BYTES, None);

        for field in [optional, member, map, bytes] {
            let shapes = extra_field_shapes(field.clone(), "/test/{data}", "*").unwrap();
            let shape = &shapes.request_shapes[0];

            assert!(
                matches!(
                    &shape.body_shape,
                    Some(RequestPartShape::PartialRequest { rust_type, fields })
                        if rust_type.as_str() == "crate::proto::test::v1::ExtraRequest"
                            && fields.len() == 1
                            && fields[0].field.name.as_ref() == field.name.as_deref().unwrap()
                ),
                "{field:?}"
            );
            assert!(shapes.generated_dtos.is_empty());
        }
    }

    #[test]
    fn optional_message_fields_still_use_a_generated_dto() {
        let mut optional = field("nested", 2, Type::TYPE_MESSAGE, Some(".test.v1.Nested"));
        optional.proto3_optional = Some(true);
        optional.oneof_index = Some(0);

        let shapes = extra_field_shapes(optional, "/test/{data}", "*").unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].body_shape,
            Some(RequestPartShape::GeneratedDto { .. })
        ));
    }

    #[test]
    fn a_oneof_member_in_the_path_settles_the_oneof() {
        let mut member = field("choice", 2, Type::TYPE_STRING, None);
        member.oneof_index = Some(0);

        let shapes = extra_field_shapes(member, "/test/{other}", "*").unwrap();
        let shape = &shapes.request_shapes[0];

        assert!(matches!(
            &shape.body_shape,
            Some(RequestPartShape::GeneratedDto { fields, .. })
                if fields.iter().map(|field| field.field.name.as_ref()).collect::<Vec<_>>()
                    == vec!["data"]
        ));
        let RequestReconstruction::FromParts { fields } = &shape.reconstruction else {
            panic!("expected parts");
        };
        assert_eq!(
            fields
                .iter()
                .map(|field| (field.field.as_ref(), field.source))
                .collect::<Vec<_>>(),
            vec![("data", FieldSource::Body), ("other", FieldSource::Path)]
        );
        assert!(matches!(
            &fields[1].slot,
            FieldSlot::Oneof { name, variant }
                if name.as_ref() == "pick"
                    && variant.as_str()
                        == "crate::proto::test::v1::__buffa::oneof::extra_request::Pick::Other"
        ));
    }

    #[test]
    fn google_protobuf_empty_plans_as_empty_request() {
        let ir = build_ir(&request(vec![
            FileDescriptorProto {
                name: Some("google/protobuf/empty.proto".into()),
                package: Some("google.protobuf".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Empty".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            FileDescriptorProto {
                name: Some("test/v1/empty.proto".into()),
                package: Some("test.v1".into()),
                service: vec![service(vec![method(
                    "Ping",
                    ".google.protobuf.Empty",
                    http_rule(2, "/ping", None),
                )])],
                ..Default::default()
            },
        ]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[1], &CodegenOptions::default()).unwrap();

        assert!(shapes.request_shapes[0].path_fields.is_empty());
        assert!(shapes.request_shapes[0].query_shape.is_none());
        assert!(shapes.request_shapes[0].body_shape.is_none());
        assert_eq!(
            shapes.request_shapes[0].reconstruction,
            RequestReconstruction::Empty
        );
    }

    #[test]
    fn client_streaming_body_wildcard_uses_streamed_request_messages() {
        let ir = build_ir(&request(vec![test_file(vec![streaming_method(
            "ClientStream",
            ".test.v1.TestRequest",
            http_rule(4, "/test:stream", Some("*")),
            true,
            false,
        )])]))
        .unwrap();

        let shapes = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap();

        assert!(matches!(
            &shapes.request_shapes[0].body_shape,
            Some(RequestPartShape::VerbatimRequest { rust_type })
                if rust_type.as_str() == "crate::proto::test::v1::TestRequest"
        ));
        assert!(shapes.request_shapes[0].path_fields.is_empty());
        assert!(shapes.request_shapes[0].query_shape.is_none());
        assert_eq!(
            shapes.request_shapes[0].reconstruction,
            RequestReconstruction::VerbatimBody
        );
    }

    #[test]
    fn client_streaming_rejects_path_parameters() {
        let ir = build_ir(&request(vec![test_file(vec![streaming_method(
            "ClientStream",
            ".test.v1.TestRequest",
            http_rule(4, "/test/{data}/stream", Some("*")),
            true,
            false,
        )])]))
        .unwrap();

        let err = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap_err();

        assert!(err.to_string().contains("cannot bind path parameters"));
    }

    #[test]
    fn client_streaming_rejects_query_parameters() {
        let ir = build_ir(&request(vec![test_file(vec![streaming_method(
            "ClientStream",
            ".test.v1.TestRequest",
            http_rule(4, "/test:stream", None),
            true,
            false,
        )])]))
        .unwrap();

        let err = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap_err();

        assert!(err.to_string().contains("cannot bind query parameters"));
    }

    #[test]
    fn client_streaming_rejects_field_body_bindings() {
        let ir = build_ir(&request(vec![single_field_file(vec![streaming_method(
            "ClientStream",
            ".test.v1.NameRequest",
            http_rule(4, "/test:stream", Some("name")),
            true,
            false,
        )])]))
        .unwrap();

        let err = plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default()).unwrap_err();

        assert!(err.to_string().contains("must use body: \"*\""));
    }

    fn generated_body_name(shape: &super::RequestShape) -> &str {
        match &shape.body_shape {
            Some(RequestPartShape::GeneratedDto { name, .. }) => name.as_ref(),
            _ => "",
        }
    }

    fn request(files: Vec<FileDescriptorProto>) -> CodeGeneratorRequest {
        CodeGeneratorRequest {
            proto_file: files,
            ..Default::default()
        }
    }

    fn test_file(methods: Vec<MethodDescriptorProto>) -> FileDescriptorProto {
        FileDescriptorProto {
            name: Some("test/v1/test.proto".into()),
            package: Some("test.v1".into()),
            message_type: vec![
                DescriptorProto {
                    name: Some("TestRequest".into()),
                    field: vec![
                        field("data", 1, Type::TYPE_STRING, None),
                        field("test_type", 2, Type::TYPE_ENUM, Some(".test.v1.Tester")),
                        field("tester", 8, Type::TYPE_MESSAGE, Some(".test.v1.Nested")),
                    ],
                    ..Default::default()
                },
                DescriptorProto {
                    name: Some("Nested".into()),
                    field: vec![field("data", 1, Type::TYPE_STRING, None)],
                    ..Default::default()
                },
            ],
            enum_type: vec![EnumDescriptorProto {
                name: Some("Tester".into()),
                ..Default::default()
            }],
            service: vec![service(methods)],
            ..Default::default()
        }
    }

    /// Plans a method whose request holds `data`, `extra` and
    /// `other`, where `other` shares the `pick` oneof with `extra` if it is a
    /// member of it.
    fn extra_field_shapes(
        extra: FieldDescriptorProto,
        path: &str,
        body: &str,
    ) -> CodegenResult<FileShapes> {
        let mut file = test_file(vec![method(
            "PostExtra",
            ".test.v1.ExtraRequest",
            http_rule(4, path, Some(body)),
        )]);
        let mut fields = vec![field("data", 1, Type::TYPE_STRING, None), extra.clone()];
        if extra.oneof_index.is_some() && extra.proto3_optional.is_none() && path.contains("other")
        {
            let mut other = field("other", 3, Type::TYPE_STRING, None);
            other.oneof_index = extra.oneof_index;
            fields.push(other);
        }
        file.message_type.push(DescriptorProto {
            name: Some("ExtraRequest".into()),
            field: fields,
            oneof_decl: vec![OneofDescriptorProto {
                name: Some("pick".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        file.message_type.push(DescriptorProto {
            name: Some("LabelsEntry".into()),
            field: vec![
                field("key", 1, Type::TYPE_STRING, None),
                field("value", 2, Type::TYPE_STRING, None),
            ],
            options: MessageField::some(MessageOptions {
                map_entry: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        });
        let ir = build_ir(&request(vec![file]))?;
        plan_file_shapes(&ir, &ir.files[0], &CodegenOptions::default())
    }

    fn single_field_file(methods: Vec<MethodDescriptorProto>) -> FileDescriptorProto {
        FileDescriptorProto {
            name: Some("test/v1/name.proto".into()),
            package: Some("test.v1".into()),
            message_type: vec![DescriptorProto {
                name: Some("NameRequest".into()),
                field: vec![field("name", 1, Type::TYPE_STRING, None)],
                ..Default::default()
            }],
            service: vec![service(methods)],
            ..Default::default()
        }
    }

    fn service(methods: Vec<MethodDescriptorProto>) -> ServiceDescriptorProto {
        ServiceDescriptorProto {
            name: Some("TestService".into()),
            method: methods,
            ..Default::default()
        }
    }

    fn method(name: &str, input_type: &str, http_rule: Vec<u8>) -> MethodDescriptorProto {
        streaming_method(name, input_type, http_rule, false, false)
    }

    fn streaming_method(
        name: &str,
        input_type: &str,
        http_rule: Vec<u8>,
        client_streaming: bool,
        server_streaming: bool,
    ) -> MethodDescriptorProto {
        let mut options = MethodOptions::default();
        options.__buffa_unknown_fields.push(UnknownField {
            number: HTTP_EXTENSION_NUMBER,
            data: UnknownFieldData::LengthDelimited(http_rule),
        });

        MethodDescriptorProto {
            name: Some(name.into()),
            input_type: Some(input_type.into()),
            output_type: Some(".test.v1.TestReply".into()),
            client_streaming: Some(client_streaming),
            server_streaming: Some(server_streaming),
            options: MessageField::some(options),
            ..Default::default()
        }
    }

    fn field(
        name: &str,
        number: i32,
        r#type: Type,
        type_name: Option<&str>,
    ) -> FieldDescriptorProto {
        FieldDescriptorProto {
            name: Some(name.into()),
            number: Some(number),
            label: Some(Label::LABEL_OPTIONAL),
            r#type: Some(r#type),
            type_name: type_name.map(Into::into),
            json_name: Some(name.into()),
            ..Default::default()
        }
    }

    fn http_rule(verb_field: u32, path: &str, body: Option<&str>) -> Vec<u8> {
        let mut bytes = Vec::new();
        Tag::new(verb_field, WireType::LengthDelimited).encode(&mut bytes);
        buffa::types::encode_string(path, &mut bytes);
        if let Some(body) = body {
            Tag::new(7, WireType::LengthDelimited).encode(&mut bytes);
            buffa::types::encode_string(body, &mut bytes);
        }
        bytes
    }
}
