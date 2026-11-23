use std::collections::HashMap;

mod pattern_utils;

use pattern_utils::PrefixPattern;

use super::{
    ast_node::AstNode,
    compiled_prog::{CompiledProg, NodeValue, PreResolvedCodePoint},
    grammar::*,
    source_range::SourceRange,
    syntax_error::SyntaxError,
    tokenizer::{TokenWithLoc, Tokenizer},
    tokens::{AsToken, FStringSegment, IntoToken, Token},
};
use crate::{
    context::DEFAULT_FUNCS,
    interp::{Interpreter, JmpWhen},
    BindContext, ByteCode, CelError, CelResult, CelValue, CelValueDyn, Program, ProgramDetails,
    StringTokenizer,
};

use crate::compile;

pub struct CelCompiler<'l> {
    tokenizer: &'l mut dyn Tokenizer,
    bindings: BindContext<'l>,

    next_label: u32,
}

impl<'l> CelCompiler<'l> {
    pub fn with_tokenizer(tokenizer: &'l mut dyn Tokenizer) -> Self {
        CelCompiler {
            tokenizer,
            bindings: BindContext::for_compile(),
            next_label: 0,
        }
    }

    pub fn compile(mut self) -> CelResult<Program> {
        let (cprog, ast) = self.parse_expression()?;

        if self.tokenizer.peek()?.is_some() {
            return Err(SyntaxError::from_location(self.tokenizer.location())
                .with_message(format!("Unexpected token: {:?}", self.tokenizer.peek()?))
                .into());
        }

        let mut prog = cprog.into_program(self.tokenizer.source().to_owned());
        prog.details_mut().add_ast(ast);

        Ok(prog)
    }

    fn new_label(&mut self) -> u32 {
        let n = self.next_label;
        self.next_label += 1;
        n
    }

    fn parse_expression(&mut self) -> CelResult<(CompiledProg, AstNode<Expr>)> {
        if let Some(Token::Match) = self.tokenizer.peek()?.as_token() {
            self.tokenizer.next()?;
            self.parse_match_expression()
        } else {
            let (lhs_node, lhs_ast) = self.parse_conditional_or()?;

            match self.tokenizer.peek()?.as_token() {
                Some(Token::Question) => {
                    self.tokenizer.next()?;
                    self.parse_turnary_expression(lhs_node, lhs_ast)
                }
                _ => {
                    let range = lhs_ast.range();
                    Ok((
                        CompiledProg::from_node(lhs_node),
                        AstNode::new(Expr::Unary(Box::new(lhs_ast)), range),
                    ))
                }
            }
        }
    }

    fn parse_turnary_expression(
        &mut self,
        or_prog: CompiledProg,
        or_ast: AstNode<ConditionalOr>,
    ) -> CelResult<(CompiledProg, AstNode<Expr>)> {
        let (expr_node, mut details) = or_prog.into_parts();

        let (true_clause_node, true_clause_ast) = self.parse_conditional_or()?;
        let (true_clause_node, true_clause_details) = true_clause_node.into_parts();

        let next = self.tokenizer.next()?;
        if next.as_token() != Some(&Token::Colon) {
            return Err(SyntaxError::from_location(self.tokenizer.location())
                .with_message(format!("Unexpected token {:?}, expected COLON", next))
                .into());
        }

        let (false_clause_node, false_clause_ast) = self.parse_expression()?;
        let (false_clause_node, false_clause_details) = false_clause_node.into_parts();

        let range = or_ast.range().surrounding(false_clause_ast.range());

        details.union_from(true_clause_details);
        details.union_from(false_clause_details);

        let turnary_node = if let NodeValue::ConstExpr(i) = expr_node {
            if i.is_err() {
                CompiledProg {
                    inner: NodeValue::ConstExpr(i),
                    details,
                }
            } else if cfg!(feature = "type_prop") {
                if i.is_truthy() {
                    CompiledProg {
                        inner: true_clause_node,
                        details,
                    }
                } else {
                    CompiledProg {
                        inner: false_clause_node,
                        details,
                    }
                }
            } else if let CelValue::Bool(b) = i {
                if b {
                    CompiledProg {
                        inner: true_clause_node,
                        details,
                    }
                } else {
                    CompiledProg {
                        inner: false_clause_node,
                        details,
                    }
                }
            } else {
                CompiledProg {
                    inner: NodeValue::ConstExpr(CelValue::from_err(CelError::Value(format!(
                        "{} cannot be converted to bool",
                        i.as_type()
                    )))),
                    details,
                }
            }
        } else {
            let true_clause_bytecode = true_clause_node.into_bytecode();
            let false_clause_bytecode = false_clause_node.into_bytecode();

            let after_true_clause = self.new_label();
            let end_label = self.new_label();

            CompiledProg {
                inner: NodeValue::Bytecode(
                    expr_node
                        .into_bytecode()
                        .into_iter()
                        .chain([PreResolvedCodePoint::JmpCond {
                            when: JmpWhen::False,
                            label: after_true_clause,
                        }])
                        .chain(true_clause_bytecode.into_iter())
                        .chain([
                            PreResolvedCodePoint::Jmp { label: end_label },
                            PreResolvedCodePoint::Label(after_true_clause),
                        ])
                        .chain(false_clause_bytecode.into_iter())
                        .chain([PreResolvedCodePoint::Label(end_label)])
                        .collect(),
                ),
                details,
            }
        };

        Ok((
            turnary_node,
            AstNode::new(
                Expr::Ternary {
                    condition: Box::new(or_ast),
                    true_clause: Box::new(true_clause_ast),
                    false_clause: Box::new(false_clause_ast),
                },
                range,
            ),
        ))
    }

    fn parse_match_expression(&mut self) -> CelResult<(CompiledProg, AstNode<Expr>)> {
        let (condition_node, condition_ast) = self.parse_expression()?;

        let mut range = condition_ast.range();

        let (node_value, mut node_details) = condition_node.into_parts();
        let mut node_bytecode = node_value.into_bytecode();

        let next = self.tokenizer.next()?;
        if next.as_token() != Some(&Token::LBrace) {
            return Err(SyntaxError::from_location(self.tokenizer.location())
                .with_message(format!("Unexpected token {:?}, expected LBRACE", next))
                .into());
        }

        let mut expressions: Vec<AstNode<MatchCase>> = Vec::new();

        let mut all_parts = Vec::new();

        let mut comma_seen = true;

        loop {
            // the rbrace at the end of the match
            let rbrace = self.tokenizer.peek()?;
            if rbrace.as_token() == Some(&Token::RBrace) {
                range = range.surrounding(rbrace.unwrap().loc);
                break;
            }

            if !comma_seen {
                return Err(SyntaxError::from_location(self.tokenizer.location())
                    .with_message("Expected COMMA".to_string())
                    .into());
            }
            comma_seen = false;

            // case
            let case_token = self.tokenizer.next()?;
            if case_token.as_token() != Some(&Token::Case) {
                return Err(SyntaxError::from_location(self.tokenizer.location())
                    .with_message(format!("Unexpected token {:?}, expected CASE", next))
                    .into());
            }
            //pattern
            let (pattern_prog, pattern_ast) = self.parse_match_pattern()?;
            let (pattern_bytecode, pattern_details) = pattern_prog.into_parts();
            let pattern_bytecode = pattern_bytecode.into_bytecode();

            node_details.union_from(pattern_details);

            let pattern_range = pattern_ast.range();

            // colon after pattern
            let colon_token = self.tokenizer.next()?;
            if colon_token.as_token() != Some(&Token::Colon) {
                return Err(SyntaxError::from_location(self.tokenizer.location())
                    .with_message(format!("Unexpected token {:?}, expected COLON", next))
                    .into());
            }

            // eval expression
            let (expr_prog, expr_ast) = self.parse_expression()?;
            let (expr_bytecode, expr_details) = expr_prog.into_parts();
            let expr_bytecode: Vec<_> = [ByteCode::Pop.into()]
                .into_iter()
                .chain(expr_bytecode.into_bytecode().into_iter())
                .collect();

            node_details.union_from(expr_details);

            let case_range = pattern_range.surrounding(expr_ast.range());

            all_parts.push((pattern_bytecode, expr_bytecode));
            expressions.push(AstNode::new(
                MatchCase {
                    pattern: pattern_ast,
                    expr: Box::new(expr_ast),
                },
                case_range,
            ));
            //
            // comma after pattern
            let comma_token = self.tokenizer.peek()?;
            if comma_token.as_token() == Some(&Token::Comma) {
                comma_seen = true;
                self.tokenizer.next()?;
            }
        }

        // consume the RBRACE
        self.tokenizer.next()?;

        // After match expression label
        let after_match_s_l = self.new_label();

        for (pattern_bytecode, expr_bytecode) in all_parts.into_iter() {
            let after_case_l = self.new_label();

            node_bytecode.push(ByteCode::Dup);
            node_bytecode.extend(pattern_bytecode.into_iter());
            node_bytecode.push(PreResolvedCodePoint::JmpCond {
                when: JmpWhen::False,
                label: after_case_l,
            });

            node_bytecode.extend(expr_bytecode);
            node_bytecode.push(PreResolvedCodePoint::Jmp {
                label: after_match_s_l,
            });
            node_bytecode.push(PreResolvedCodePoint::Label(after_case_l));
        }

        node_bytecode.extend([
            ByteCode::Pop.into(),
            ByteCode::Push(CelValue::from_null()).into(),
            PreResolvedCodePoint::Label(after_match_s_l),
        ]);

        Ok((
            CompiledProg::new(NodeValue::Bytecode(node_bytecode), node_details),
            AstNode::new(
                Expr::Match {
                    condition: Box::new(condition_ast),
                    cases: expressions,
                },
                range,
            ),
        ))
    }

    fn parse_match_pattern(&mut self) -> CelResult<(CompiledProg, AstNode<MatchPattern>)> {
        let start = self.tokenizer.location();
        let mut prefix_pattern = PrefixPattern::Eq;

        if let Some(t) = self.tokenizer.peek()? {
            if let Token::Ident(i) = t.token() {
                let i = i.clone();
                if i == "_" {
                    self.tokenizer.next()?;
                    let range = SourceRange::new(start, self.tokenizer.location());

                    return Ok((
                        CompiledProg::with_bytecode(
                            [
                                ByteCode::Pop,                     // pop off the pattern value
                                ByteCode::Push(CelValue::true_()), // push true
                            ]
                            .into_iter()
                            .collect(),
                        ),
                        AstNode::new(
                            MatchPattern::Any(AstNode::new(MatchAnyPattern {}, range)),
                            range,
                        ),
                    ));
                } else if self.bindings.get_type(&i).is_some() {
                    self.tokenizer.next()?;
                    return Ok((
                        CompiledProg::with_bytecode(
                            [
                                ByteCode::Push(CelValue::Ident("type".to_owned())),
                                ByteCode::Call(1),
                                ByteCode::Push(CelValue::Ident(i.clone())),
                                ByteCode::Eq,
                            ]
                            .into_iter()
                            .collect(),
                        ),
                        AstNode::new(
                            MatchPattern::Type(AstNode::new(
                                MatchTypePattern::from_type_str(&i),
                                SourceRange::new(start, self.tokenizer.location()),
                            )),
                            SourceRange::new(start, self.tokenizer.location()),
                        ),
                    ));
                }
            }

            if let Some(token_prefix_pattern) = PrefixPattern::from_token(t.token()) {
                self.tokenizer.next()?;
                prefix_pattern = token_prefix_pattern;
            }
        }

        let op_range = SourceRange::new(start, self.tokenizer.location());

        let (or_prod, or_ast) = self.parse_conditional_or()?;
        let or_details = or_prod.details().clone();
        let mut or_bc = or_prod.into_unresolved_bytecode();

        or_bc.push(prefix_pattern.as_bytecode());

        Ok((
            CompiledProg::new(NodeValue::Bytecode(or_bc), or_details),
            AstNode::new(
                MatchPattern::Cmp {
                    op: AstNode::new(prefix_pattern.as_ast(), op_range),
                    or: Box::new(or_ast),
                },
                SourceRange::new(start, self.tokenizer.location()),
            ),
        ))
    }

    fn parse_conditional_or(&mut self) -> CelResult<(CompiledProg, AstNode<ConditionalOr>)> {
        let (mut current_node, mut current_ast) = into_unary(self.parse_conditional_and()?);

        let label = self.new_label();

        while let Some(Token::OrOr) = self.tokenizer.peek()?.as_token() {
            self.tokenizer.next()?;
            let (rhs_node, rhs_ast) = self.parse_conditional_and()?;

            let jmp_node = CompiledProg::with_code_points(vec![
                PreResolvedCodePoint::Bytecode(ByteCode::Test),
                PreResolvedCodePoint::Bytecode(ByteCode::Dup),
                PreResolvedCodePoint::JmpCond {
                    when: JmpWhen::True,
                    label,
                },
            ]);

            let range = current_ast.range().surrounding(rhs_ast.range());

            current_ast = AstNode::new(
                ConditionalOr::Binary {
                    lhs: Box::new(current_ast),
                    rhs: rhs_ast,
                },
                range,
            );
            current_node = compile!(
                [ByteCode::Or.into()],
                current_node.or(&rhs_node),
                current_node,
                jmp_node,
                rhs_node
            );
        }

        current_node.append_if_bytecode([PreResolvedCodePoint::Label(label)]);

        Ok((current_node, current_ast))
    }

    fn parse_conditional_and(&mut self) -> CelResult<(CompiledProg, AstNode<ConditionalAnd>)> {
        let (mut current_node, mut current_ast) = into_unary(self.parse_relation()?);

        let label = self.new_label();

        while let Some(Token::AndAnd) = self.tokenizer.peek()?.as_token() {
            self.tokenizer.next()?;
            let (rhs_node, rhs_ast) = self.parse_relation()?;

            let jmp_node = CompiledProg::with_code_points(vec![
                PreResolvedCodePoint::Bytecode(ByteCode::Test),
                PreResolvedCodePoint::Bytecode(ByteCode::Dup),
                PreResolvedCodePoint::JmpCond {
                    when: JmpWhen::False,
                    label,
                },
            ]);

            let range = current_ast.range().surrounding(rhs_ast.range());

            current_ast = AstNode::new(
                ConditionalAnd::Binary {
                    lhs: Box::new(current_ast),
                    rhs: rhs_ast,
                },
                range,
            );
            current_node = compile!(
                [ByteCode::And.into()],
                current_node.and(rhs_node),
                current_node,
                jmp_node,
                rhs_node
            );
        }
        current_node.append_if_bytecode([PreResolvedCodePoint::Label(label)]);

        Ok((current_node, current_ast))
    }

    fn parse_relation(&mut self) -> CelResult<(CompiledProg, AstNode<Relation>)> {
        let (mut current_node, mut current_ast) = into_unary(self.parse_addition()?);

        loop {
            match self.tokenizer.peek()?.as_token() {
                Some(Token::LessThan) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Lt,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Lt.into()],
                        current_node.lt(rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::LessEqual) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Le,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Le.into()],
                        current_node.le(rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::EqualEqual) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Eq,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Eq.into()],
                        CelValueDyn::eq(&current_node, &rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::NotEqual) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Ne,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Ne.into()],
                        current_node.neq(rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::GreaterEqual) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Ge,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Ge.into()],
                        current_node.ge(rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::GreaterThan) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::Gt,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Gt.into()],
                        current_node.gt(rhs_node),
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::In) => {
                    self.tokenizer.next()?;
                    let (rhs_node, rhs_ast) = self.parse_addition()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Relation::Binary {
                            lhs: Box::new(current_ast),
                            op: Relop::In,
                            rhs: rhs_ast,
                        },
                        range,
                    );
                    current_node = compile!(
                        [ByteCode::In.into()],
                        current_node.in_(rhs_node),
                        current_node,
                        rhs_node
                    )
                }
                _ => break,
            }
        }

        Ok((current_node, current_ast))
    }

    fn parse_addition(&mut self) -> CelResult<(CompiledProg, AstNode<Addition>)> {
        let (mut current_node, mut current_ast) = into_unary(self.parse_multiplication()?);

        loop {
            match self.tokenizer.peek()?.as_token() {
                Some(Token::Add) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_multiplication()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Addition::Binary {
                            lhs: Box::new(current_ast),
                            op: AddOp::Add,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Add.into()],
                        current_node + rhs_node,
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::Minus) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_multiplication()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Addition::Binary {
                            lhs: Box::new(current_ast),
                            op: AddOp::Sub,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Sub.into()],
                        current_node - rhs_node,
                        current_node,
                        rhs_node
                    );
                }
                _ => break,
            }
        }

        Ok((current_node, current_ast))
    }

    fn parse_multiplication(&mut self) -> CelResult<(CompiledProg, AstNode<Multiplication>)> {
        let (mut current_node, mut current_ast) = into_unary(self.parse_unary()?);

        loop {
            match self.tokenizer.peek()?.as_token() {
                Some(Token::Multiply) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_unary()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Multiplication::Binary {
                            lhs: Box::new(current_ast),
                            op: MultOp::Mult,
                            rhs: rhs_ast,
                        },
                        range,
                    );
                    current_node = compile!(
                        [ByteCode::Mul.into()],
                        current_node * rhs_node,
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::Divide) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_unary()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Multiplication::Binary {
                            lhs: Box::new(current_ast),
                            op: MultOp::Div,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Div.into()],
                        current_node / rhs_node,
                        current_node,
                        rhs_node
                    );
                }
                Some(Token::Mod) => {
                    self.tokenizer.next()?;

                    let (rhs_node, rhs_ast) = self.parse_unary()?;
                    let range = current_ast.range().surrounding(rhs_ast.range());

                    current_ast = AstNode::new(
                        Multiplication::Binary {
                            lhs: Box::new(current_ast),
                            op: MultOp::Mod,
                            rhs: rhs_ast,
                        },
                        range,
                    );

                    current_node = compile!(
                        [ByteCode::Mod.into()],
                        current_node % rhs_node,
                        current_node,
                        rhs_node
                    );
                }
                _ => break,
            }
        }

        Ok((current_node, current_ast))
    }

    fn parse_unary(&mut self) -> CelResult<(CompiledProg, AstNode<Unary>)> {
        match self.tokenizer.peek()?.as_token() {
            Some(Token::Not) => {
                let (not, not_ast) = self.parse_not_list()?;
                let (member, member_ast) = self.parse_member()?;

                let range = not_ast.range().surrounding(member_ast.range());

                Ok((
                    member.append_result(not),
                    AstNode::new(
                        Unary::NotMember {
                            nots: not_ast,
                            member: member_ast,
                        },
                        range,
                    ),
                ))
            }
            Some(Token::Minus) => {
                // Consume the leading minus here rather than in parse_neg_list so we can
                // look at the token behind it.
                let minus_loc = match self.tokenizer.next()? {
                    Some(TokenWithLoc { loc, .. }) => loc,
                    None => {
                        return Err(SyntaxError::from_location(self.tokenizer.location())
                            .with_message("Expected '-' got NOTHING".to_string())
                            .into())
                    }
                };

                if let Some(&TokenWithLoc {
                    token: Token::IntLit(val),
                    loc: lit_loc,
                }) = self.tokenizer.peek()?
                {
                    self.tokenizer.next()?;

                    // A member prime after the literal means the minus applies to the whole
                    // member expression, so `-5.foo()` keeps its `-(5.foo())` grouping and
                    // must not be folded.
                    let folds = !matches!(
                        self.tokenizer.peek()?,
                        Some(&TokenWithLoc {
                            token: Token::Dot | Token::LParen | Token::LBracket,
                            ..
                        })
                    );

                    if folds {
                        // Fold `-<int literal>` into one negative constant. Negating at
                        // runtime cannot represent i64::MIN, so -9223372036854775808 — a
                        // valid CEL int64 literal — would otherwise overflow.
                        let negated = negate_int_literal(val).ok_or_else(|| {
                            SyntaxError::from_location(lit_loc.start()).with_message(format!(
                                "Integer literal -{} is out of range for int64",
                                val
                            ))
                        })?;

                        let range = minus_loc.surrounding(lit_loc);
                        let member_ast = AstNode::new(
                            Member {
                                primary: AstNode::new(
                                    Primary::Literal(LiteralsAndKeywords::IntegerLit(negated)),
                                    range,
                                ),
                                member: Vec::new(),
                            },
                            range,
                        );

                        return Ok((
                            CompiledProg::with_const(negated.into()),
                            AstNode::new(Unary::Member(member_ast), range),
                        ));
                    }

                    // Not folded: rebuild what parse_neg_list + parse_member would have
                    // produced for a single minus applied to this literal.
                    let lit = int_literal(val).ok_or_else(|| {
                        SyntaxError::from_location(lit_loc.start()).with_message(format!(
                            "Integer literal {} is out of range for int64",
                            val
                        ))
                    })?;

                    let (member, member_ast) = self.parse_member_tail(
                        CompiledProg::with_const(lit.into()),
                        AstNode::new(
                            Primary::Literal(LiteralsAndKeywords::IntegerLit(lit)),
                            lit_loc,
                        ),
                    )?;

                    let neg_ast = AstNode::new(
                        NegList::List {
                            tail: Box::new(AstNode::new(NegList::EmptyList, minus_loc)),
                        },
                        minus_loc,
                    );
                    let neg = CompiledProg::with_code_points(vec![ByteCode::Neg.into()]);
                    let range = member_ast.range().surrounding(minus_loc);

                    return Ok((
                        member.append_result(neg),
                        AstNode::new(
                            Unary::NegMember {
                                negs: neg_ast,
                                member: member_ast,
                            },
                            range,
                        ),
                    ));
                }

                // Any remaining minuses belong to the neg list; prepend the one consumed above.
                let (rest, rest_ast) = self.parse_neg_list()?;
                let (member, member_ast) = self.parse_member()?;

                let neg_ast = AstNode::new(
                    NegList::List {
                        tail: Box::new(rest_ast),
                    },
                    minus_loc,
                );
                let neg = compile!([ByteCode::Neg.into()], rest, rest);
                let range = member_ast.range().surrounding(minus_loc);

                Ok((
                    member.append_result(neg),
                    AstNode::new(
                        Unary::NegMember {
                            negs: neg_ast,
                            member: member_ast,
                        },
                        range,
                    ),
                ))
            }
            _ => Ok(into_unary(self.parse_member()?)),
        }
    }

    fn parse_not_list(&mut self) -> CelResult<(CompiledProg, AstNode<NotList>)> {
        match self.tokenizer.peek()? {
            Some(&TokenWithLoc {
                token: Token::Not,
                loc,
            }) => {
                self.tokenizer.next()?;

                let (not_list, ast) = self.parse_not_list()?;
                let node = compile!([ByteCode::Not.into()], not_list, not_list);

                let range = ast.range().surrounding(loc);

                Ok((
                    node,
                    AstNode::new(
                        NotList::List {
                            tail: Box::new(ast),
                        },
                        range,
                    ),
                ))
            }
            _ => {
                let start_loc = self.tokenizer.location();
                Ok((
                    CompiledProg::empty(),
                    AstNode::new(NotList::EmptyList, SourceRange::new(start_loc, start_loc)),
                ))
            }
        }
    }

    fn parse_neg_list(&mut self) -> CelResult<(CompiledProg, AstNode<NegList>)> {
        match self.tokenizer.peek()? {
            Some(&TokenWithLoc {
                token: Token::Minus,
                loc,
            }) => {
                self.tokenizer.next()?;

                let (neg_list, ast) = self.parse_neg_list()?;
                let node = compile!([ByteCode::Neg.into()], neg_list, neg_list);

                let range = ast.range().surrounding(loc);

                Ok((
                    node,
                    AstNode::new(
                        NegList::List {
                            tail: Box::new(ast),
                        },
                        range,
                    ),
                ))
            }
            _ => {
                let start_loc = self.tokenizer.location();
                Ok((
                    CompiledProg::empty(),
                    AstNode::new(NegList::EmptyList, SourceRange::new(start_loc, start_loc)),
                ))
            }
        }
    }

    fn parse_member(&mut self) -> CelResult<(CompiledProg, AstNode<Member>)> {
        let (primary_node, primary_ast) = self.parse_primary()?;
        self.parse_member_tail(primary_node, primary_ast)
    }

    /// Parse the member-prime chain (`.field`, `(args)`, `[index]`) that follows an
    /// already-parsed primary. Split out of `parse_member` so a caller that has built a
    /// primary itself — see the negative-literal fold in `parse_unary` — can reuse it.
    fn parse_member_tail(
        &mut self,
        primary_node: CompiledProg,
        primary_ast: AstNode<Primary>,
    ) -> CelResult<(CompiledProg, AstNode<Member>)> {
        let mut member_prime_node = CompiledProg::from_node(primary_node);
        let mut member_prime_ast: Vec<AstNode<MemberPrime>> = Vec::new();

        loop {
            let mut ident_access_chain: Vec<(String, AstNode<Ident>)> = Vec::new();
            while matches!(
                self.tokenizer.peek()?,
                Some(&TokenWithLoc {
                    token: Token::Dot,
                    ..
                })
            ) {
                self.tokenizer.next()?;
                match self.tokenizer.next()? {
                    Some(TokenWithLoc {
                        token: Token::Ident(ident),
                        loc,
                    }) => ident_access_chain.push((ident.clone(), AstNode::new(Ident(ident), loc))),
                    Some(other) => {
                        return Err(SyntaxError::from_location(self.tokenizer.location())
                            .with_message(format!("Expected IDENT got {:?}", other))
                            .into());
                    }
                    None => {
                        return Err(SyntaxError::from_location(self.tokenizer.location())
                            .with_message("Expected IDENT got NOTHING".to_string())
                            .into());
                    }
                }
            }

            let last_ident = ident_access_chain.pop();

            for (ident, ident_ast) in ident_access_chain {
                let r = ident_ast.range();
                member_prime_ast.push(AstNode::new(
                    MemberPrime::MemberAccess { ident: ident_ast },
                    r,
                ));

                member_prime_node = CompiledProg::from_children2_w_bytecode_cannone(
                    member_prime_node,
                    CompiledProg::with_const(CelValue::from_ident(&ident)),
                    vec![ByteCode::Access],
                    |o, c| {
                        if let CelValue::Ident(s) = c {
                            if o.is_obj() {
                                match o.access(s) {
                                    CelValue::Err(_) => None,
                                    o => Some(o),
                                }
                            } else {
                                None
                            }
                        } else {
                            Some(CelValue::from_err(CelError::value(
                                "Accessor must be ident",
                            )))
                        }
                    },
                )
            }

            match self.tokenizer.peek()? {
                Some(&TokenWithLoc {
                    token: Token::LParen,
                    loc,
                }) => {
                    self.tokenizer.next()?;

                    let args = self.parse_expression_list(Token::RParen)?;

                    let token = self.tokenizer.next()?;
                    if let Some(TokenWithLoc {
                        token: Token::RParen,
                        loc: rparen_loc,
                    }) = token
                    {
                        let args_len = args.len();

                        let mut args_ast = Vec::new();
                        let mut resolved_args: Vec<CelValue> = Vec::new();

                        let mut arg_details: Vec<ProgramDetails> = Vec::new();

                        // Resolve each arg's bytecode and detect bare-identifier binders.
                        // A single-ident arg (e.g. `x` in `list.map(x, ...)`) is encoded as
                        // a Binder so macros can distinguish loop-variable names from
                        // expression arguments without running bytecode through an interpreter.
                        for (a, ast) in args.into_iter() {
                            args_ast.push(ast);

                            let (c, d) = a.into_parts();
                            arg_details.push(d);

                            let bc = c.into_bytecode().resolve();

                            let pushed_val = if bc.len() == 1 {
                                if let ByteCode::Push(CelValue::Ident(name)) = &bc[0] {
                                    CelValue::Binder(name.clone())
                                } else {
                                    bc.into()
                                }
                            } else {
                                bc.into()
                            };
                            resolved_args.push(pushed_val);
                        }

                        // Validate argument shapes for known default macros at compile time.
                        // The macro name is the trailing `.ident` for a method call
                        // (`list.map(...)`), or the primary ident for a direct call
                        // (`hasThen(...)`).
                        let macro_name = match (&last_ident, primary_ast.node()) {
                            (Some((ident, _)), _) => Some(ident.as_str()),
                            (None, Primary::Ident(Ident(callee)))
                                if member_prime_ast.is_empty() =>
                            {
                                Some(callee.as_str())
                            }
                            _ => None,
                        };
                        if let Some(name) = macro_name {
                            Self::validate_macro_args(name, &resolved_args, loc)?;

                            // Macro binders (e.g. `x` in `list.map(x, x + 1)`) are loop
                            // variables, not program inputs. Drop them from the params of the
                            // args evaluated in the binder scope. Uses outside that scope (the
                            // receiver, or reduce's initial value) still count as params.
                            if let Some((_, _, binder_positions)) = Self::macro_shape(name) {
                                let outer_scope_args = Self::macro_outer_scope_args(name);
                                for &pos in binder_positions {
                                    if let Some(CelValue::Binder(name)) = resolved_args.get(pos) {
                                        for (i, d) in arg_details.iter_mut().enumerate() {
                                            if !outer_scope_args.contains(&i) {
                                                d.remove_param(name);
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let mut details = ProgramDetails::new();
                        for d in arg_details {
                            details.union_from(d);
                        }

                        // Arguments are pushed in reverse so they are popped off the stack in order.
                        let mut args_node = CompiledProg::empty();
                        for pushed_val in resolved_args.into_iter().rev() {
                            args_node =
                                args_node.append_result(CompiledProg::with_code_points(vec![
                                    ByteCode::Push(pushed_val).into(),
                                ]))
                        }

                        // A direct call like `size(x)` compiles its callee through
                        // parse_primary, which records the name as a param. It's a function,
                        // not an input, so drop it. This runs before the args are merged so
                        // `f(f)` still reports the argument, and keeps the impure flag.
                        if last_ident.is_none() && member_prime_ast.is_empty() {
                            if let Primary::Ident(Ident(callee)) = primary_ast.node() {
                                member_prime_node.details_mut().remove_param(callee);
                            }
                        }

                        member_prime_node.details_mut().union_from(details);
                        if let Some((last_ident, last_ident_ast)) = last_ident {
                            if DEFAULT_FUNCS.iter().any(|f| f.0 == last_ident && !f.2) {
                                member_prime_node.details_mut().mark_impure();
                            }

                            member_prime_node = args_node.consume_child(
                                CompiledProg::from_children2_w_bytecode_cannone(
                                    member_prime_node,
                                    CompiledProg::with_const(CelValue::Ident(last_ident)),
                                    vec![ByteCode::CallMethod(args_len as u32)],
                                    |_o, _c| None,
                                ),
                            );

                            let r = last_ident_ast.range();

                            member_prime_ast.push(AstNode::new(
                                MemberPrime::MemberAccess {
                                    ident: last_ident_ast,
                                },
                                r,
                            ));
                        } else {
                            member_prime_node = args_node
                                .consume_child(member_prime_node)
                                .consume_child(CompiledProg::with_code_points(vec![
                                    ByteCode::Call(args_len as u32).into(),
                                ]));

                            member_prime_node = self.check_for_const(member_prime_node);

                            member_prime_ast.push(AstNode::new(
                                MemberPrime::Call {
                                    call: AstNode::new(
                                        ExprList { exprs: args_ast },
                                        loc.surrounding(rparen_loc),
                                    ),
                                },
                                loc.surrounding(rparen_loc),
                            ));
                        }
                    } else {
                        return Err(SyntaxError::from_location(self.tokenizer.location())
                            .with_message(format!(
                                "Unexpected token {}, expected RPARAN",
                                token.map_or("NOTHING".to_string(), |x| format!("{:?}", x))
                            ))
                            .into());
                    }
                }
                Some(&TokenWithLoc {
                    token: Token::LBracket,
                    loc,
                }) => {
                    self.tokenizer.next()?;

                    if let Some((last_ident, last_ident_ast)) = last_ident {
                        member_prime_node = CompiledProg::from_children2_w_bytecode_cannone(
                            member_prime_node,
                            CompiledProg::with_const(CelValue::Ident(last_ident)),
                            vec![ByteCode::Access],
                            |o, c| {
                                if let CelValue::Ident(s) = c {
                                    if o.is_obj() {
                                        match o.access(s) {
                                            CelValue::Err(_) => None,
                                            o => Some(o),
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    Some(CelValue::from_err(CelError::value(
                                        "Accessor must be ident",
                                    )))
                                }
                            },
                        );

                        let r = last_ident_ast.range();

                        member_prime_ast.push(AstNode::new(
                            MemberPrime::MemberAccess {
                                ident: last_ident_ast,
                            },
                            r,
                        ));
                    }

                    let (index_node, index_ast) = self.parse_expression()?;

                    match self.tokenizer.next()? {
                        Some(TokenWithLoc {
                            token: Token::RBracket,
                            loc: rbracket_loc,
                        }) => {
                            member_prime_node = compile!(
                                [ByteCode::Index.into()],
                                member_prime_node.index(index_node),
                                member_prime_node,
                                index_node
                            );

                            member_prime_ast.push(AstNode::new(
                                MemberPrime::ArrayAccess { access: index_ast },
                                loc.surrounding(rbracket_loc),
                            ));
                        }
                        next_token => {
                            return Err(SyntaxError::from_location(self.tokenizer.location())
                                .with_message(format!(
                                    "Unexpected token {}, expected RBRACKET",
                                    next_token
                                        .map_or("NOTHING".to_string(), |x| format!("{:?}", x))
                                ))
                                .into());
                        }
                    }
                }
                _ => {
                    if let Some((last_ident, last_ident_ast)) = last_ident {
                        member_prime_node = CompiledProg::from_children2_w_bytecode_cannone(
                            member_prime_node,
                            CompiledProg::with_const(CelValue::Ident(last_ident)),
                            vec![ByteCode::Access],
                            |o, c| {
                                if let CelValue::Ident(s) = c {
                                    if o.is_obj() {
                                        match o.access(s) {
                                            CelValue::Err(_) => None,
                                            o => Some(o),
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    Some(CelValue::from_err(CelError::value(
                                        "Accessor must be ident",
                                    )))
                                }
                            },
                        );

                        let r = last_ident_ast.range();

                        member_prime_ast.push(AstNode::new(
                            MemberPrime::MemberAccess {
                                ident: last_ident_ast,
                            },
                            r,
                        ));
                    }
                }
            }

            if !matches!(
                self.tokenizer.peek()?,
                Some(&TokenWithLoc {
                    token: Token::Dot | Token::LParen | Token::LBracket,
                    ..
                })
            ) {
                break;
            }
        }

        let mut range = primary_ast.range();
        for m in member_prime_ast.iter() {
            range = range.surrounding(m.range());
        }

        Ok((
            member_prime_node,
            AstNode::new(
                Member {
                    primary: primary_ast,
                    member: member_prime_ast,
                },
                range,
            ),
        ))
    }

    fn parse_primary(&mut self) -> CelResult<(CompiledProg, AstNode<Primary>)> {
        match self.tokenizer.next()? {
            Some(TokenWithLoc {
                token: Token::Ident(val),
                loc,
            }) => {
                let impure = DEFAULT_FUNCS.iter().any(|f| f.0 == val && !f.2);

                let mut p = CompiledProg::with_code_points(vec![ByteCode::Push(
                    CelValue::from_ident(&val),
                )
                .into()])
                .add_ident(&val);
                let ast = AstNode::new(Primary::Ident(Ident(val.clone())), loc);

                if impure {
                    p.details_mut().mark_impure();
                }

                Ok((p, ast))
            }
            Some(TokenWithLoc {
                token: Token::LParen,
                loc,
            }) => {
                let (expr, expr_ast) = self.parse_expression()?;

                let next_token = self.tokenizer.next();
                let rparen_loc = match next_token? {
                    Some(TokenWithLoc {
                        token: Token::RParen,
                        loc,
                    }) => loc,
                    Some(TokenWithLoc { token, loc }) => {
                        return Err(CelError::syntax(
                            SyntaxError::from_location(loc.start())
                                .with_message(format!("Expected RPAREN got {:?}", token)),
                        ))
                    }
                    None => {
                        return Err(CelError::syntax(
                            SyntaxError::from_location(loc.start())
                                .with_message("Open paren!".to_owned()),
                        ))
                    }
                };

                Ok((
                    CompiledProg::from_node(expr),
                    AstNode::new(Primary::Parens(expr_ast), loc.surrounding(rparen_loc)),
                ))
            }
            Some(TokenWithLoc {
                token: Token::LBracket,
                loc,
            }) => {
                // list construction
                let expr_node_list = self.parse_expression_list(Token::RBracket)?;
                let expr_list_len = expr_node_list.len();
                let (expr_list, expr_list_ast): (Vec<_>, Vec<_>) =
                    expr_node_list.into_iter().unzip();

                let range = if let Some(TokenWithLoc {
                    token: Token::RBracket,
                    loc: rbracket_loc,
                }) = self.tokenizer.peek()?
                {
                    loc.surrounding(*rbracket_loc)
                } else {
                    return Err(SyntaxError::from_location(self.tokenizer.location())
                        .with_message("Unexpected token, expected RBRACKET".to_string())
                        .into());
                };

                self.tokenizer.next()?;

                Ok((
                    CompiledProg::from_children_w_bytecode(
                        expr_list,
                        vec![ByteCode::MkList(expr_list_len as u32)],
                        |c| c.into(),
                    ),
                    AstNode::new(
                        Primary::ListConstruction(AstNode::new(
                            ExprList {
                                exprs: expr_list_ast,
                            },
                            range,
                        )),
                        range,
                    ),
                ))
            }
            Some(TokenWithLoc {
                token: Token::LBrace,
                loc,
            }) => {
                // Dictionary construction
                let obj_init = self.parse_obj_inits()?;

                let range = if let Some(&TokenWithLoc {
                    token: Token::RBrace,
                    loc: rbrace_loc,
                }) = self.tokenizer.peek()?
                {
                    self.tokenizer.next()?;

                    loc.surrounding(rbrace_loc)
                } else {
                    return Err(SyntaxError::from_location(self.tokenizer.location())
                        .with_message("Unexpected token, expected RBRACE".to_string())
                        .into());
                };

                let obj_init_len = obj_init.len();
                debug_assert!(obj_init_len % 2 == 0);

                let mut init_asts = Vec::new();

                let (compiled_children, children_ast): (Vec<_>, Vec<_>) =
                    obj_init.into_iter().unzip();

                let mut children_ast_iter = children_ast.into_iter();
                // init is created as value then key for mkdict stack
                while let Some(val_ast) = children_ast_iter.next() {
                    let key_ast = children_ast_iter.next().unwrap();

                    let range = key_ast.range().surrounding(val_ast.range());

                    init_asts.push(AstNode::new(
                        ObjInit {
                            key: key_ast,
                            value: val_ast,
                        },
                        range,
                    ));
                }

                let new_ast = AstNode::new(
                    Primary::ObjectInit(AstNode::new(ObjInits { inits: init_asts }, range)),
                    range,
                );

                Ok((
                    CompiledProg::from_children_w_bytecode(
                        compiled_children,
                        vec![ByteCode::MkDict(obj_init_len as u32 / 2)],
                        |vals| {
                            let mut obj_map = HashMap::new();
                            for i in (0..vals.len()).step_by(2) {
                                let key = if let CelValue::String(ref k) = vals[i + 1] {
                                    k
                                } else {
                                    return CelValue::from_err(CelError::value(
                                        "Only strings can be object keys",
                                    ));
                                };

                                obj_map.insert(key.clone(), vals[i].clone());
                            }

                            obj_map.into()
                        },
                    ),
                    new_ast,
                ))
            }
            Some(TokenWithLoc {
                token: Token::UIntLit(val),
                loc,
            }) => Ok((
                CompiledProg::with_const(val.into()),
                AstNode::new(Primary::Literal(LiteralsAndKeywords::UnsignedLit(val)), loc),
            )),
            Some(TokenWithLoc {
                token: Token::IntLit(val),
                loc,
            }) => {
                // A literal reaching here is not negated — parse_unary folds `-<int literal>`
                // before it gets this far — so it must fit an int64 on its own.
                let val = int_literal(val).ok_or_else(|| {
                    SyntaxError::from_location(loc.start())
                        .with_message(format!("Integer literal {} is out of range for int64", val))
                })?;

                Ok((
                    CompiledProg::with_const(val.into()),
                    AstNode::new(Primary::Literal(LiteralsAndKeywords::IntegerLit(val)), loc),
                ))
            }
            Some(TokenWithLoc {
                token: Token::FloatLit(val),
                loc,
            }) => Ok((
                CompiledProg::with_const((val).into()),
                AstNode::new(Primary::Literal(LiteralsAndKeywords::FloatingLit(val)), loc),
            )),
            Some(TokenWithLoc {
                token: Token::StringLit(val),
                loc,
            }) => Ok((
                CompiledProg::with_const(val.clone().into()),
                AstNode::new(
                    Primary::Literal(LiteralsAndKeywords::StringLit(val.clone())),
                    loc,
                ),
            )),
            Some(TokenWithLoc {
                token: Token::ByteStringLit(val),
                loc,
            }) => Ok((
                CompiledProg::with_const(val.clone().into()),
                AstNode::new(
                    Primary::Literal(LiteralsAndKeywords::ByteStringLit(val.into())),
                    loc,
                ),
            )),
            Some(TokenWithLoc {
                token: Token::FStringLit(segments),
                loc,
            }) => {
                let mut bytecode = Vec::<PreResolvedCodePoint>::new();

                let mut details = ProgramDetails::new();

                for segment in segments.iter() {
                    match segment {
                        FStringSegment::Lit(c) => {
                            bytecode.push(ByteCode::Push(CelValue::String(c.clone())).into())
                        }
                        FStringSegment::Expr(e) => {
                            let mut tok = StringTokenizer::with_input(e);
                            let mut comp = CelCompiler::with_tokenizer(&mut tok);

                            let (e, _) = comp.parse_expression()?;

                            let (c, d) = e.into_parts();

                            details.union_from(d);

                            bytecode.push(
                                ByteCode::Push(CelValue::ByteCode(c.into_bytecode().resolve()))
                                    .into(),
                            );
                        }
                    }
                    bytecode.push(ByteCode::Push(CelValue::Ident("string".to_string())).into());
                    bytecode.push(ByteCode::Call(1).into());
                }

                // Reverse it so its evaluated in order on the stack
                bytecode.push(ByteCode::FmtString(segments.len() as u32).into());

                let mut prog = CompiledProg::with_code_points(bytecode);
                prog.details_mut().union_from(details);

                Ok((
                    prog,
                    AstNode::new(
                        Primary::Literal(LiteralsAndKeywords::FStringList(segments.clone())),
                        loc,
                    ),
                ))
            }
            Some(TokenWithLoc {
                token: Token::BoolLit(val),
                loc,
            }) => Ok((
                CompiledProg::with_const(val.into()),
                AstNode::new(Primary::Literal(LiteralsAndKeywords::BooleanLit(val)), loc),
            )),
            Some(TokenWithLoc {
                token: Token::Null,
                loc,
            }) => Ok((
                CompiledProg::with_const(CelValue::from_null()),
                AstNode::new(Primary::Literal(LiteralsAndKeywords::NullLit), loc),
            )),
            _ => Err(SyntaxError::from_location(self.tokenizer.location())
                .with_message(format!(
                    "unexpected {:?}! expecting PRIMARY",
                    self.tokenizer.peek()
                ))
                .into()),
        }
    }

    fn parse_expression_list(
        &mut self,
        ending: Token,
    ) -> CelResult<Vec<(CompiledProg, AstNode<Expr>)>> {
        let mut exprs = Vec::new();

        'outer: loop {
            if let Some(val) = self.tokenizer.peek()?.as_token() {
                if *val == ending {
                    break 'outer;
                }
            }

            let compiled = self.parse_expression()?;
            exprs.push(compiled);

            match self.tokenizer.peek()?.as_token() {
                Some(Token::Comma) => {
                    self.tokenizer.next()?;
                    continue;
                }
                _ => break 'outer,
            }
        }

        Ok(exprs)
    }

    fn parse_obj_inits(&mut self) -> CelResult<Vec<(CompiledProg, AstNode<Expr>)>> {
        let mut inits = Vec::new();

        'outer: loop {
            if self.tokenizer.peek()?.as_token() == Some(&Token::RBrace) {
                break 'outer;
            }

            let compiled_key = self.parse_expression()?;

            let next_token = self.tokenizer.next()?.into_token();
            if next_token != Some(Token::Colon) {
                return Err(SyntaxError::from_location(self.tokenizer.location())
                    .with_message(format!("Invalid token: expected ':' got {:?}", next_token))
                    .into());
            }
            // MkDict expects value then key
            let compiled_value = self.parse_expression()?;

            inits.push(compiled_value);
            inits.push(compiled_key);

            match self.tokenizer.peek()?.as_token() {
                Some(Token::Comma) => {
                    self.tokenizer.next()?;
                    continue;
                }
                _ => break 'outer,
            }
        }

        Ok(inits)
    }

    /// Shape of the built-in macros: `(min_args, max_args, binder_positions)`.
    /// Returns `None` for names that are not built-in macros.
    fn macro_shape(name: &str) -> Option<(usize, usize, &'static [usize])> {
        Some(match name {
            "has" => (1, 1, &[]),
            "hasThen" => (3, 4, &[1]),
            "hasAll" | "hasAny" => (0, usize::MAX, &[]),
            "bind" => (3, 3, &[0]),
            "all" | "count" | "exists" | "exists_one" | "filter" | "find" | "flatMap" => {
                (2, 2, &[0])
            }
            "map" => (2, 3, &[0]),
            "reduce" => (4, 4, &[0, 1]),
            "coalesce" => (1, usize::MAX, &[]),
            _ => return None,
        })
    }

    /// Argument positions of a built-in macro that are evaluated in the caller's scope rather
    /// than the macro's binder scope (e.g. the initial value of `reduce`).
    fn macro_outer_scope_args(name: &str) -> &'static [usize] {
        match name {
            "reduce" => &[3],
            // hasThen(path, x, then, else?): path and else are evaluated outside x's scope.
            "hasThen" => &[0, 3],
            // bind(x, value, expr): value is evaluated outside x's scope.
            "bind" => &[1],
            _ => &[],
        }
    }

    #[inline]
    /// Validate argument shapes for known default macros at compile time.
    ///
    /// Checks arity and that positional binder arguments (loop-variable names like `x` in
    /// `list.map(x, x + 1)`) were encoded as [`CelValue::Binder`] rather than expressions.
    /// Returns a [`SyntaxError`] if the call does not match the expected shape.
    ///
    /// Only validates names that match built-in macros; unknown names are passed through
    /// unchanged so user-defined functions/macros with those names still compile.
    fn validate_macro_args(name: &str, args: &[CelValue], loc: SourceRange) -> CelResult<()> {
        let Some((min_args, max_args, binder_positions)) = Self::macro_shape(name) else {
            return Ok(());
        };

        if args.len() < min_args || args.len() > max_args {
            let arity_desc = if min_args == max_args {
                format!("exactly {}", min_args)
            } else if max_args == usize::MAX {
                format!("at least {}", min_args)
            } else {
                format!("{} to {}", min_args, max_args)
            };
            return Err(SyntaxError::from_location(loc.start())
                .with_message(format!(
                    "macro `{}` expects {} argument(s), got {}",
                    name,
                    arity_desc,
                    args.len()
                ))
                .into());
        }

        for &pos in binder_positions {
            if pos < args.len() && !matches!(args[pos], CelValue::Binder(_)) {
                return Err(SyntaxError::from_location(loc.start())
                    .with_message(format!(
                        "macro `{}` argument {} must be a bare identifier (e.g. `x`), not an expression",
                        name, pos
                    ))
                    .into());
            }
        }

        Ok(())
    }

    fn check_for_const(&self, member_prime_node: CompiledProg) -> CompiledProg {
        if member_prime_node.details().impure() {
            return member_prime_node;
        }

        let mut i = Interpreter::empty();
        i.add_bindings(&self.bindings);

        let (c, d) = member_prime_node.into_parts();

        let bc = c.into_bytecode().resolve();
        let r = i.run_raw(&bc, true);

        let mut prog = match r {
            Ok(v) => CompiledProg::with_const(v),
            Err(_) => CompiledProg::with_bytecode(bc),
        };

        prog.details_mut().union_from(d);
        prog
    }
}

/// The tokenizer scans every signed int literal into a u64, so range checking is the
/// compiler's job. Returns None when the digits do not fit an int64.
fn int_literal(val: u64) -> Option<i64> {
    if val <= i64::MAX as u64 {
        Some(val as i64)
    } else {
        None
    }
}

/// As `int_literal`, but for digits preceded by a unary minus. i64::MIN has no positive
/// counterpart, so 9223372036854775808 is only in range with the minus applied.
fn negate_int_literal(val: u64) -> Option<i64> {
    if val == i64::MAX as u64 + 1 {
        Some(i64::MIN)
    } else {
        int_literal(val).map(|v| -v)
    }
}

#[cfg(test)]
mod test {
    use test_case::test_case;

    use crate::compiler::string_tokenizer::StringTokenizer;
    use crate::{ByteCode, CelValue, Program};

    use super::CelCompiler;

    // A minus directly preceding an int literal is folded into a negative constant, so
    // int64::MIN is reachable as a literal even though negating it at runtime overflows.
    #[test_case("-5", CelValue::Int(-5); "negative literal")]
    #[test_case("-9223372036854775808", CelValue::Int(i64::MIN); "int64 min literal")]
    #[test_case("9223372036854775807", CelValue::Int(i64::MAX); "int64 max literal")]
    fn negative_int_literal_folds(input: &str, expected: CelValue) {
        let prog = Program::from_source(input).unwrap();

        assert_eq!(
            prog.bytecode().as_slice(),
            &[ByteCode::Push(expected)],
            "expected a single folded Push, got:\n{}",
            prog.dumps_bc()
        );
    }

    // Digits that do not fit an int64 are a compile error rather than a silent wrap.
    #[test_case("9223372036854775808"; "int64 max plus one")]
    #[test_case("-9223372036854775809"; "int64 min minus one")]
    fn out_of_range_int_literal_is_error(input: &str) {
        assert!(Program::from_source(input).is_err());
    }

    // The fold must not change grouping: a second minus, or a member prime after the
    // literal, both keep the runtime negation.
    #[test_case("--5"; "double negation")]
    #[test_case("-foo"; "negated ident")]
    fn negation_not_folded(input: &str) {
        let prog = Program::from_source(input).unwrap();

        assert!(
            prog.bytecode().iter().any(|op| matches!(op, ByteCode::Neg)),
            "expected a runtime Neg, got:\n{}",
            prog.dumps_bc()
        );
    }

    #[test_case("3+1"; "addition")]
    #[test_case("(1+foo) / 23"; "with literal")]
    #[test_case("(true || false) + 23"; "with boolean")]
    #[test_case("foo.bar"; "member access")]
    #[test_case("foo[3]"; "list access")]
    #[test_case("foo.bar()"; "member call")]
    #[test_case("foo()"; "empty function call")]
    #[test_case("foo(3)"; "function call")]
    #[test_case("1"; "just 1")]
    #[test_case("foo"; "an ident")]
    #[test_case("foo.bar.baz"; "deep member access")]
    #[test_case("--foo"; "double neg")]
    #[test_case("foo || true"; "or")]
    #[test_case("int(foo.bar && foo.baz) + 4 - (8 * 7)"; "complex")]
    #[test_case("true ? 3 : 1"; "ternary")]
    #[test_case("[1, 2, 3 + 3, 4 * 2, \"fish\"]"; "list construction")]
    fn test_parser(input: &str) {
        let mut tokenizer = StringTokenizer::with_input(input);
        CelCompiler::with_tokenizer(&mut tokenizer)
            .compile()
            .unwrap();
    }

    #[test]
    fn syntax_error() {
        let mut tokenizer = StringTokenizer::with_input("3 + 4 ) - 3");

        let e = CelCompiler::with_tokenizer(&mut tokenizer).compile();

        assert!(e.is_err());
        let _ = format!("{}", e.unwrap_err());
    }

    // Wrapping a method-style macro in a standalone function call triggers check_for_const,
    // which runs the full bytecode through the compile interpreter. For this to succeed, the
    // macro must be registered in COMPILE_MACROS. These tests verify that count, find, and
    // flatMap are correctly rolled up to constants at compile time.

    #[test]
    fn count_macro_compile_rollup() {
        // bool() accepts Int, allowing check_for_const to evaluate the whole expression.
        // count([1,2,3], x > 0) == 3, bool(3) == true.
        let prog = Program::from_source("bool([1,2,3].count(x, x > 0))").unwrap();
        let bc = prog.bytecode();

        if cfg!(feature = "type_prop") {
            assert!(
                !bc.iter().any(|op| matches!(op, ByteCode::CallMethod(_))),
                "expected no CallMethod — count should be rolled up at compile time, got:\n{}",
                prog.dumps_bc()
            );
            assert_eq!(
                bc.as_slice(),
                &[ByteCode::Push(CelValue::Bool(true))],
                "expected single Push(Bool(true)), got:\n{}",
                prog.dumps_bc()
            );
        } else {
            // Without type_prop there is no bool(Int) overload, so check_for_const
            // cannot evaluate the wrapper and the bool() call survives to runtime.
            assert!(
                bc.iter().any(|op| matches!(op, ByteCode::Call(_))),
                "expected the bool() call to survive without type_prop, got:\n{}",
                prog.dumps_bc()
            );
        }
    }

    #[test]
    fn find_macro_compile_rollup() {
        // bool() accepts any value, allowing check_for_const to evaluate the whole expression.
        // find([1,2,3], x > 1) == 2, bool(2) == true.
        let prog = Program::from_source("bool([1,2,3].find(x, x > 1))").unwrap();
        let bc = prog.bytecode();

        if cfg!(feature = "type_prop") {
            assert!(
                !bc.iter().any(|op| matches!(op, ByteCode::CallMethod(_))),
                "expected no CallMethod — find should be rolled up at compile time, got:\n{}",
                prog.dumps_bc()
            );
            assert_eq!(
                bc.as_slice(),
                &[ByteCode::Push(CelValue::Bool(true))],
                "expected single Push(Bool(true)), got:\n{}",
                prog.dumps_bc()
            );
        } else {
            // Without type_prop there is no bool(Int) overload, so check_for_const
            // cannot evaluate the wrapper and the bool() call survives to runtime.
            assert!(
                bc.iter().any(|op| matches!(op, ByteCode::Call(_))),
                "expected the bool() call to survive without type_prop, got:\n{}",
                prog.dumps_bc()
            );
        }
    }

    #[test]
    fn flat_map_macro_compile_rollup() {
        // size() accepts a list, allowing check_for_const to evaluate the whole expression.
        // flatMap([1,2,3], x, [x, x*10]) == [1,10,2,20,3,30], size(...) == 6.
        let prog = Program::from_source("size([1,2,3].flatMap(x, [x, x*10]))").unwrap();
        let bc = prog.bytecode();

        assert!(
            !bc.iter().any(|op| matches!(op, ByteCode::CallMethod(_))),
            "expected no CallMethod — flatMap should be rolled up at compile time, got:\n{}",
            prog.dumps_bc()
        );
        assert_eq!(
            bc.as_slice(),
            &[ByteCode::Push(CelValue::UInt(6))],
            "expected single Push(UInt(6)), got:\n{}",
            prog.dumps_bc()
        );
    }

    // Compile-time macro argument shape validation tests.
    // These verify that misuse of built-in macros is caught at parse/compile time
    // rather than silently failing at runtime.

    #[test]
    fn filter_macro_rejects_expression_in_binder_position() {
        // First arg to filter() must be a bare ident, not `x + 1`
        let err = Program::from_source("[1,2,3].filter(x + 1, x > 0)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("argument 0") && msg.contains("bare identifier"),
            "expected binder-position error, got: {}",
            msg
        );
    }

    #[test]
    fn map_macro_rejects_expression_in_binder_position() {
        let err = Program::from_source("[1,2,3].map(x * 2, x + 1)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("argument 0") && msg.contains("bare identifier"),
            "expected binder-position error, got: {}",
            msg
        );
    }

    #[test]
    fn reduce_macro_rejects_expression_in_second_binder_position() {
        // Second arg of reduce() must be a bare ident too
        let err = Program::from_source("[1,2,3].reduce(acc, n + 1, acc + n, 0)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("argument 1") && msg.contains("bare identifier"),
            "expected binder-position error for arg 1, got: {}",
            msg
        );
    }

    #[test]
    fn filter_macro_rejects_wrong_arity() {
        let err = Program::from_source("[1,2,3].filter(x)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("filter") && msg.contains("exactly 2"),
            "expected arity error for filter, got: {}",
            msg
        );
    }

    #[test]
    fn has_macro_rejects_wrong_arity() {
        let err = Program::from_source("foo.has(a, b)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("has") && msg.contains("exactly 1"),
            "expected arity error for has, got: {}",
            msg
        );
    }

    #[test]
    fn reduce_macro_rejects_wrong_arity() {
        let err = Program::from_source("[1,2,3].reduce(a, b, a + b)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("reduce") && msg.contains("exactly 4"),
            "expected arity error for reduce, got: {}",
            msg
        );
    }

    #[test]
    fn map_macro_accepts_two_args() {
        // Sanity: valid 2-arg map still compiles
        Program::from_source("[1,2,3].map(x, x + 1)").unwrap();
    }

    #[test]
    fn map_macro_accepts_three_args() {
        // Sanity: valid 3-arg map (filter+map) still compiles
        Program::from_source("[1,2,3].map(x, x > 1, x * 10)").unwrap();
    }

    #[test]
    fn reduce_macro_accepts_four_args() {
        Program::from_source("[1,2,3].reduce(acc, n, acc + n, 0)").unwrap();
    }

    #[test]
    fn has_macro_rejects_wrong_arity_direct_call() {
        let err = Program::from_source("has(a, b)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("has") && msg.contains("exactly 1"),
            "expected arity error for has, got: {}",
            msg
        );
    }

    fn sorted_params(source: &str) -> Vec<String> {
        let prog = Program::from_source(source).unwrap();
        let mut params: Vec<String> = prog.params().into_iter().map(String::from).collect();
        params.sort();
        params
    }

    #[test]
    fn macro_binder_not_a_param() {
        assert!(sorted_params("[1,2,3].map(x, x * 2)").is_empty());
        assert!(sorted_params("[1,2,3].filter(x, x > 1)").is_empty());
        assert!(sorted_params("[1,2,3].map(x, x > 1, x * 2)").is_empty());
        assert!(sorted_params("[1,2,3].reduce(acc, n, acc + n, 0)").is_empty());
        assert_eq!(sorted_params("foo.map(x, x * y)"), vec!["foo", "y"]);
        assert_eq!(
            sorted_params("[1].map(x, [2].map(y, x + y + z))"),
            vec!["z"]
        );
    }

    #[test]
    fn macro_binder_used_outside_macro_is_a_param() {
        assert_eq!(sorted_params("x.map(x, x * 2)"), vec!["x"]);
        assert_eq!(sorted_params("x + size([1].map(x, x))"), vec!["x"]);
        assert_eq!(sorted_params("[1].map(x, x) + [x]"), vec!["x"]);
        // reduce's initial value is evaluated outside the binder scope.
        assert_eq!(
            sorted_params("[1].reduce(acc, n, acc + n, acc)"),
            vec!["acc"]
        );
    }

    #[test]
    fn coalesce_macro_rejects_no_args() {
        let err = Program::from_source("coalesce()").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("coalesce") && msg.contains("at least 1"),
            "expected arity error for coalesce, got: {}",
            msg
        );
    }

    #[test]
    fn has_then_macro_rejects_wrong_arity() {
        let err = Program::from_source("hasThen(a.b, x)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("hasThen") && msg.contains("3 to 4"),
            "expected arity error for hasThen, got: {}",
            msg
        );
    }

    #[test]
    fn has_then_macro_rejects_expression_binder() {
        let err = Program::from_source("hasThen(a.b, x + 1, true)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("hasThen") && msg.contains("bare identifier"),
            "expected binder error for hasThen, got: {}",
            msg
        );
    }

    #[test]
    fn bind_macro_rejects_wrong_arity() {
        let err = Program::from_source("bind(x, 1)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bind") && msg.contains("exactly 3"),
            "expected arity error for bind, got: {}",
            msg
        );
    }

    #[test]
    fn bind_macro_rejects_expression_binder() {
        let err = Program::from_source("bind(1, x, x + 1)").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bind") && msg.contains("bare identifier"),
            "expected binder error for bind, got: {}",
            msg
        );
    }

    #[test_case("has(a.b)"; "has")]
    #[test_case("hasThen(a.b, x, x)"; "hasThen")]
    #[test_case("hasThen(a.b, x, x, 0)"; "hasThen with else")]
    #[test_case("hasAll(a.b, c.d)"; "hasAll")]
    #[test_case("hasAny(a.b, c.d)"; "hasAny")]
    #[test_case("bind(x, a.b, x + 1)"; "bind")]
    #[test_case("coalesce(a.b, 0)"; "coalesce")]
    fn direct_call_macros_accept_valid_args(prog: &str) {
        Program::from_source(prog).unwrap();
    }
}
