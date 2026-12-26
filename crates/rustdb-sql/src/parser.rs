//! Parser: tokens → syntax tree.
//!
//! Hand-written recursive descent. Each grammar rule in the design note §4 is one
//! method. Expressions use one method per precedence level (§5), lowest first:
//!
//! ```text
//! or         := and (OR and)*
//! and        := not (AND not)*
//! not        := NOT not | comparison
//! comparison := additive [(= | <> | < | <= | > | >=) additive | IS [NOT] NULL
//!                         | [NOT] IN ( select ) | [NOT] IN ( or (, or)* )]
//! additive   := term ((+ | -) term)*
//! term       := unary ((* | /) unary)*
//! unary      := - unary | primary
//! primary    := literal | column | call | ( or ) | ( select ) | EXISTS ( select )
//! column     := name [. name]
//! call       := name ( * ) | name ( [or (, or)*] ) | CAST ( or AS type )
//! ```
//!
//! Subqueries (Phase 4b part 3) are whole SELECTs in brackets. Their brackets count
//! against the bracket limit with those around them, and a subquery adds its deepest
//! expression to the depth of the tree it stands in, so the stack guards below hold
//! across subqueries. At most `MAX_SUBQUERY_DEPTH` are nested.
//!
//! FROM (Phase 4b part 2):
//!
//! ```text
//! from       := table_ref join*
//! table_ref  := name [[AS] name]
//! join       := [INNER] JOIN table_ref ON or
//!             | LEFT [OUTER] JOIN table_ref ON or
//!             | CROSS JOIN table_ref
//! ```
//!
//! Indexes and EXPLAIN (Phase 5):
//!
//! ```text
//! create_index := CREATE [UNIQUE] INDEX name ON name ( name (, name)* )
//! drop_index   := DROP INDEX name
//! reindex      := REINDEX name
//! analyze      := ANALYZE [name]           (Phase 8)
//! explain      := EXPLAIN statement        (not EXPLAIN again)
//!               | EXPLAIN ANALYZE select   (Phase 8)
//! ```
//!
//! Transactions (Phase 7):
//!
//! ```text
//! begin    := BEGIN [TRANSACTION] | START TRANSACTION
//! commit   := COMMIT [TRANSACTION] | END
//! rollback := ROLLBACK [TRANSACTION]
//! ```
//!
//! Users (Phase 10):
//!
//! ```text
//! create_user  := CREATE USER name PASSWORD text [ADMIN]
//! set_password := ALTER USER name PASSWORD text
//! drop_user    := DROP USER name
//! grant        := GRANT rights ON name TO name
//! revoke       := REVOKE rights ON name FROM name
//! rights       := ALL | right (, right)*      right := SELECT | INSERT | UPDATE | DELETE
//! show         := SHOW USERS | SHOW GRANTS
//! ```
//!
//! Views, triggers, functions and full-text indexes (Phase 13):
//!
//! ```text
//! fulltext  := CREATE FULLTEXT INDEX name ON name ( name )
//! view      := CREATE VIEW name AS select
//! trigger   := CREATE TRIGGER name AFTER (INSERT | UPDATE | DELETE) ON name [WHEN or]
//!              DO (insert | update | delete | RAISE text)
//! function  := CREATE FUNCTION name ( [name type (, name type)*] ) RETURNS type AS or
//! drop      := DROP (VIEW | TRIGGER | FUNCTION) name
//! show      := SHOW VIEWS | SHOW TRIGGERS | SHOW FUNCTIONS
//! ```
//!
//! `UNIQUE`, `INDEX`, `REINDEX`, `ANALYZE`, `EXPLAIN`, the transaction words and those for
//! users are not reserved
//! words: like type names, they are recognised only where they stand above, so tables
//! and columns called `index` or `end` (made before) can still be named.
//!
//! Comparisons do not chain: `a = b = c` is an error, not `(a = b) = c`.
//! Every error is `Error::Syntax("line:column: expected X, found Y")`.

use rustdb_common::{Error, Result};

use crate::ast::{
    BinaryOp, CallArgs, ColumnDef, ColumnRef, Defined, Expr, FromClause, Function, InSet,
    InsertSource, Join, JoinKind, Literal, OrderBy, Password, Real, Right, Select, SelectItem,
    Statement, TableRef, Trigger, TriggerAction, TriggerEvent, TypeName, UnaryOp,
};
use crate::lexer::tokenize;
use crate::token::{Keyword, Pos, Token, TokenKind};
use crate::{MAX_BRACKET_DEPTH, MAX_EXPRESSION_DEPTH, MAX_JOIN_TABLES, MAX_SUBQUERY_DEPTH};

/// Parses one or more statements separated by `;`. The last `;` is optional.
/// Empty statements (`;;`) are allowed and skipped; empty input gives no statements.
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    parse_with(sql, &[])
}

/// [`parse`], with a value for each `?` in the text, in order (Phase 12). A value takes
/// the place of a whole token, so nothing in it can be read as SQL.
pub fn parse_with(sql: &str, values: &[Literal]) -> Result<Vec<Statement>> {
    let mut parser = Parser::new(sql)?;
    parser.put_values(values)?;
    let mut statements = Vec::new();
    loop {
        while parser.eat(&TokenKind::Semicolon) {}
        if parser.at(&TokenKind::Eof) {
            return Ok(statements);
        }
        statements.push(parser.statement()?);
        if !parser.at(&TokenKind::Eof) {
            parser.expect(&TokenKind::Semicolon, "';' or end of input")?;
        }
    }
}

/// Parses a single expression (used by tests and, later, by the shell).
pub fn parse_expression(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(sql)?;
    let expr = parser.expr()?;
    parser.expect(&TokenKind::Eof, "end of input")?;
    Ok(expr)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
    /// Brackets the parser is inside of right now.
    brackets: usize,
    /// NOT and minus signs the parser is inside of right now.
    unary_nesting: usize,
    /// Subqueries the parser is inside of right now.
    subqueries: usize,
}

impl Parser {
    fn new(sql: &str) -> Result<Parser> {
        Ok(Parser {
            tokens: tokenize(sql)?,
            at: 0,
            brackets: 0,
            unary_nesting: 0,
            subqueries: 0,
        })
    }

    fn put_values(&mut self, values: &[Literal]) -> Result<()> {
        let mut places = 0;
        for token in &mut self.tokens {
            if token.kind == TokenKind::Question {
                if let Some(value) = values.get(places) {
                    token.kind = TokenKind::Value(value.clone());
                }
                places += 1;
            }
        }
        if places != values.len() {
            return Err(Error::InvalidInput(format!(
                "the SQL has {places} places for values (?), and {} values were given",
                values.len()
            )));
        }
        Ok(())
    }

    // ----- token helpers -----

    fn peek(&self) -> &Token {
        // The lexer always ends with Eof, and `advance` never moves past it.
        &self.tokens[self.at]
    }

    fn pos(&self) -> Pos {
        self.peek().pos
    }

    fn advance(&mut self) -> Token {
        let token = self.tokens[self.at].clone();
        if self.at + 1 < self.tokens.len() {
            self.at += 1;
        }
        token
    }

    fn at(&self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn at_keyword(&self, keyword: Keyword) -> bool {
        self.at(&TokenKind::Keyword(keyword))
    }

    /// Consumes the token if it is `kind`.
    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        self.eat(&TokenKind::Keyword(keyword))
    }

    /// Whether the current token is the unreserved word `word` (lowercase).
    fn at_word(&self, word: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Ident(w) if w == word)
    }

    /// Consumes the unreserved word `word` (lowercase) if it is next.
    fn eat_word(&mut self, word: &str) -> bool {
        if self.at_word(word) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// An error at the current token: "expected `what`, found <token>".
    fn unexpected(&self, what: &str) -> Error {
        let token = self.peek();
        Error::Syntax(format!(
            "{}: expected {what}, found {}",
            token.pos, token.kind
        ))
    }

    fn expect(&mut self, kind: &TokenKind, what: &str) -> Result<()> {
        if self.eat(kind) {
            Ok(())
        } else {
            Err(self.unexpected(what))
        }
    }

    fn expect_keyword(&mut self, keyword: Keyword) -> Result<()> {
        self.expect(&TokenKind::Keyword(keyword), keyword.as_str())
    }

    /// A table or column name. `what` names it in the error ("table name").
    fn name(&mut self, what: &str) -> Result<String> {
        if let TokenKind::Ident(name) = &self.peek().kind {
            let name = name.clone();
            self.advance();
            return Ok(name);
        }
        if let TokenKind::Keyword(k) = self.peek().kind {
            let pos = self.pos();
            return Err(Error::Syntax(format!(
                "{pos}: expected {what}, found {} ({} is a reserved word)",
                k.as_str(),
                k.as_str()
            )));
        }
        Err(self.unexpected(what))
    }

    /// `item (, item)*`.
    fn comma_list<T>(&mut self, mut item: impl FnMut(&mut Parser) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(&TokenKind::Comma) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    // ----- statements -----

    fn statement(&mut self) -> Result<Statement> {
        const STATEMENT: &str = "a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, \
             REINDEX, ANALYZE, EXPLAIN, BEGIN, COMMIT, ROLLBACK, GRANT, REVOKE, SHOW)";
        if let Some(statement) = self.transaction_control()? {
            return Ok(statement);
        }
        if let Some(statement) = self.administration()? {
            return Ok(statement);
        }
        if self.eat_word("explain") {
            if self.at_word("explain") {
                return Err(self.unexpected("a statement to explain (not EXPLAIN again)"));
            }
            if self.eat_word("analyze") {
                if !self.at_keyword(Keyword::Select) {
                    return Err(self.unexpected("SELECT after EXPLAIN ANALYZE"));
                }
                return self.select().map(Statement::ExplainAnalyze);
            }
            return Ok(Statement::Explain(Box::new(self.statement()?)));
        }
        if self.eat_word("reindex") {
            let table = self.name("table name")?;
            return Ok(Statement::Reindex { table });
        }
        if self.eat_word("analyze") {
            let table = if self.at(&TokenKind::Semicolon) || self.at(&TokenKind::Eof) {
                None
            } else {
                Some(self.name("table name")?)
            };
            return Ok(Statement::Analyze { table });
        }
        let TokenKind::Keyword(keyword) = self.peek().kind else {
            return Err(self.unexpected(STATEMENT));
        };
        match keyword {
            Keyword::Create => self.create(),
            Keyword::Drop => self.drop(),
            Keyword::Insert => self.insert(),
            Keyword::Select => self.select().map(Statement::Select),
            Keyword::Update => self.update(),
            Keyword::Delete => self.delete(),
            _ => Err(self.unexpected(STATEMENT)),
        }
    }

    /// `BEGIN`, `START TRANSACTION`, `COMMIT`, `END` or `ROLLBACK`, if one starts here.
    fn transaction_control(&mut self) -> Result<Option<Statement>> {
        let statement = if self.eat_word("begin") {
            Statement::Begin
        } else if self.eat_word("start") {
            if !self.eat_word("transaction") {
                return Err(self.unexpected("TRANSACTION"));
            }
            return Ok(Some(Statement::Begin));
        } else if self.eat_word("commit") {
            Statement::Commit
        } else if self.eat_word("end") {
            return Ok(Some(Statement::Commit));
        } else if self.eat_word("rollback") {
            Statement::Rollback
        } else {
            return Ok(None);
        };
        self.eat_word("transaction");
        Ok(Some(statement))
    }

    /// `ALTER USER`, `GRANT`, `REVOKE`, `SHOW`, `BACKUP`, `PROMOTE` or `STOP SESSION`, if one
    /// starts here.
    fn administration(&mut self) -> Result<Option<Statement>> {
        if self.eat_word("alter") {
            if !self.eat_word("user") {
                return Err(self.unexpected("USER"));
            }
            let name = self.name("user name")?;
            let password = self.password()?;
            return Ok(Some(Statement::SetPassword { name, password }));
        }
        if self.eat_word("show") {
            if self.eat_word("users") {
                return Ok(Some(Statement::ShowUsers));
            }
            if self.eat_word("grants") {
                return Ok(Some(Statement::ShowGrants));
            }
            if self.eat_word("tables") {
                return Ok(Some(Statement::ShowTables));
            }
            for (word, columns) in [("columns", true), ("indexes", false)] {
                if self.eat_word(word) {
                    self.expect_keyword(Keyword::From)?;
                    let table = self.name("table name")?;
                    return Ok(Some(match columns {
                        true => Statement::ShowColumns { table },
                        false => Statement::ShowIndexes { table },
                    }));
                }
            }
            for (word, what) in [
                ("views", Defined::View),
                ("triggers", Defined::Trigger),
                ("functions", Defined::Function),
            ] {
                if self.eat_word(word) {
                    return Ok(Some(Statement::ShowDefinitions { what }));
                }
            }
            if self.eat_word("status") {
                return Ok(Some(Statement::ShowStatus));
            }
            if self.eat_word("sessions") {
                return Ok(Some(Statement::ShowSessions));
            }
            return Err(self.unexpected(
                "TABLES, COLUMNS, INDEXES, VIEWS, TRIGGERS, FUNCTIONS, USERS, GRANTS, STATUS \
                 or SESSIONS",
            ));
        }
        if self.eat_word("backup") {
            if !self.eat_word("to") {
                return Ok(Some(Statement::Backup { name: None }));
            }
            let TokenKind::String(name) = &self.peek().kind else {
                return Err(self.unexpected("a name in quotes"));
            };
            let name = Some(name.clone());
            self.advance();
            return Ok(Some(Statement::Backup { name }));
        }
        if self.eat_word("promote") {
            return Ok(Some(Statement::Promote));
        }
        if self.eat_word("stop") {
            if !self.eat_word("session") {
                return Err(self.unexpected("SESSION"));
            }
            let TokenKind::Integer(id) = self.peek().kind else {
                return Err(self.unexpected("the number of a session"));
            };
            self.advance();
            return Ok(Some(Statement::StopSession { id }));
        }
        let grant = self.eat_word("grant");
        if !grant && !self.eat_word("revoke") {
            return Ok(None);
        }
        let rights = if self.eat_word("all") {
            vec![Right::All]
        } else {
            self.comma_list(|p| {
                for (keyword, right) in [
                    (Keyword::Select, Right::Select),
                    (Keyword::Insert, Right::Insert),
                    (Keyword::Update, Right::Update),
                    (Keyword::Delete, Right::Delete),
                ] {
                    if p.eat_keyword(keyword) {
                        return Ok(right);
                    }
                }
                Err(p.unexpected("SELECT, INSERT, UPDATE, DELETE or ALL"))
            })?
        };
        self.expect_keyword(Keyword::On)?;
        let table = self.name("table name")?;
        if grant {
            if !self.eat_word("to") {
                return Err(self.unexpected("TO"));
            }
        } else {
            self.expect_keyword(Keyword::From)?;
        }
        let user = self.name("user name")?;
        Ok(Some(if grant {
            Statement::Grant {
                rights,
                table,
                user,
            }
        } else {
            Statement::Revoke {
                rights,
                table,
                user,
            }
        }))
    }

    /// `PASSWORD 'text'`.
    fn password(&mut self) -> Result<Password> {
        if !self.eat_word("password") {
            return Err(self.unexpected("PASSWORD"));
        }
        match &self.peek().kind {
            TokenKind::String(text) => {
                let password = Password(text.clone());
                self.advance();
                Ok(password)
            }
            _ => Err(self.unexpected("a password in quotes")),
        }
    }

    fn create(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Create)?;
        if self.eat_word("user") {
            let name = self.name("user name")?;
            let password = self.password()?;
            let admin = self.eat_word("admin");
            return Ok(Statement::CreateUser {
                name,
                password,
                admin,
            });
        }
        if self.eat_keyword(Keyword::Database) {
            let name = self.name("database name")?;
            return Ok(Statement::CreateDatabase { name });
        }
        if self.eat_word("unique") {
            if !self.eat_word("index") {
                return Err(self.unexpected("INDEX"));
            }
            return self.create_index(true);
        }
        if self.eat_word("index") {
            return self.create_index(false);
        }
        if self.eat_word("fulltext") {
            return self.create_fulltext_index();
        }
        if self.eat_word("view") {
            let name = self.name("view name")?;
            self.expect_keyword(Keyword::As)?;
            if !self.at_keyword(Keyword::Select) {
                return Err(self.unexpected("SELECT"));
            }
            let select = Box::new(self.select()?);
            return Ok(Statement::CreateView { name, select });
        }
        if self.eat_word("trigger") {
            return self.create_trigger();
        }
        if self.eat_word("function") {
            return self.create_function();
        }
        if !self.eat_keyword(Keyword::Table) {
            return Err(self.unexpected(
                "TABLE, INDEX, UNIQUE INDEX, FULLTEXT INDEX, VIEW, TRIGGER, FUNCTION, USER or \
                 DATABASE",
            ));
        }
        let name = self.name("table name")?;
        self.expect(&TokenKind::LParen, "'('")?;
        let columns = self.comma_list(Parser::column_def)?;
        self.expect(&TokenKind::RParen, "',' or ')'")?;
        Ok(Statement::CreateTable { name, columns })
    }

    /// `name type [NOT NULL] [PRIMARY KEY]`, the two constraints in any order, each
    /// at most once.
    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.name("column name")?;
        let data_type = self.type_name()?;
        let mut not_null = false;
        let mut primary_key = false;
        loop {
            let pos = self.pos();
            if self.eat_keyword(Keyword::Not) {
                self.expect_keyword(Keyword::Null)?;
                if not_null {
                    return Err(Error::Syntax(format!("{pos}: NOT NULL is given twice")));
                }
                not_null = true;
            } else if self.eat_keyword(Keyword::Primary) {
                self.expect_keyword(Keyword::Key)?;
                if primary_key {
                    return Err(Error::Syntax(format!("{pos}: PRIMARY KEY is given twice")));
                }
                primary_key = true;
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name,
            data_type,
            not_null,
            primary_key,
        })
    }

    /// `INTEGER`, `TEXT`, `BOOLEAN`, `REAL`, `JSON` or `VECTOR(n)`, in any case. They are
    /// names to the lexer.
    fn type_name(&mut self) -> Result<TypeName> {
        let data_type = match &self.peek().kind {
            TokenKind::Ident(name) => match name.as_str() {
                "integer" => Some(TypeName::Integer),
                "text" => Some(TypeName::Text),
                "boolean" => Some(TypeName::Boolean),
                "real" => Some(TypeName::Real),
                "json" => Some(TypeName::Json),
                "vector" => {
                    self.advance();
                    return self.vector_type();
                }
                _ => None,
            },
            _ => None,
        };
        match data_type {
            Some(t) => {
                self.advance();
                Ok(t)
            }
            None => {
                Err(self.unexpected("a type (INTEGER, REAL, TEXT, BOOLEAN, JSON or VECTOR(n))"))
            }
        }
    }

    /// After `VECTOR`: `(n)`.
    fn vector_type(&mut self) -> Result<TypeName> {
        self.expect(&TokenKind::LParen, "'(' (as in VECTOR(3))")?;
        let size = match self.peek().kind {
            TokenKind::Integer(n) => u16::try_from(n).ok().filter(|n| *n > 0),
            _ => return Err(self.unexpected("how many numbers a VECTOR has")),
        };
        let Some(size) = size else {
            return Err(Error::Syntax(format!(
                "{}: a VECTOR cannot have this many numbers",
                self.pos()
            )));
        };
        self.advance();
        self.expect(&TokenKind::RParen, "')'")?;
        Ok(TypeName::Vector(size))
    }

    /// After `CREATE FULLTEXT`.
    fn create_fulltext_index(&mut self) -> Result<Statement> {
        if !self.eat_word("index") {
            return Err(self.unexpected("INDEX"));
        }
        let name = self.name("index name")?;
        self.expect_keyword(Keyword::On)?;
        let table = self.name("table name")?;
        self.expect(&TokenKind::LParen, "'('")?;
        let column = self.name("column name")?;
        self.expect(&TokenKind::RParen, "')' (a FULLTEXT index has one column)")?;
        Ok(Statement::CreateFulltextIndex {
            name,
            table,
            column,
        })
    }

    /// After `CREATE TRIGGER`.
    fn create_trigger(&mut self) -> Result<Statement> {
        let name = self.name("trigger name")?;
        if !self.eat_word("after") {
            return Err(self.unexpected("AFTER"));
        }
        let event = if self.eat_keyword(Keyword::Insert) {
            TriggerEvent::Insert
        } else if self.eat_keyword(Keyword::Update) {
            TriggerEvent::Update
        } else if self.eat_keyword(Keyword::Delete) {
            TriggerEvent::Delete
        } else {
            return Err(self.unexpected("INSERT, UPDATE or DELETE"));
        };
        self.expect_keyword(Keyword::On)?;
        let table = self.name("table name")?;
        let when = match self.eat_word("when") {
            true => Some(self.expr()?),
            false => None,
        };
        if !self.eat_word("do") {
            return Err(self.unexpected(if when.is_some() { "DO" } else { "WHEN or DO" }));
        }
        let action = if self.eat_word("raise") {
            let TokenKind::String(text) = &self.peek().kind else {
                return Err(self.unexpected("a message in quotes"));
            };
            let text = text.clone();
            self.advance();
            TriggerAction::Raise(text)
        } else {
            let statement = match self.peek().kind {
                TokenKind::Keyword(Keyword::Insert) => self.insert()?,
                TokenKind::Keyword(Keyword::Update) => self.update()?,
                TokenKind::Keyword(Keyword::Delete) => self.delete()?,
                _ => return Err(self.unexpected("INSERT, UPDATE, DELETE or RAISE")),
            };
            TriggerAction::Statement(Box::new(statement))
        };
        Ok(Statement::CreateTrigger(Trigger {
            name,
            event,
            table,
            when,
            action,
        }))
    }

    /// After `CREATE FUNCTION`.
    fn create_function(&mut self) -> Result<Statement> {
        let name = self.name("function name")?;
        self.expect(&TokenKind::LParen, "'('")?;
        let mut parameters = Vec::new();
        if !self.at(&TokenKind::RParen) {
            parameters =
                self.comma_list(|p| Ok((p.name("the name of a parameter")?, p.type_name()?)))?;
        }
        self.expect(&TokenKind::RParen, "',' or ')'")?;
        if !self.eat_word("returns") {
            return Err(self.unexpected("RETURNS"));
        }
        let returns = self.type_name()?;
        self.expect_keyword(Keyword::As)?;
        let body = self.expr()?;
        Ok(Statement::CreateFunction(Function {
            name,
            parameters,
            returns,
            body,
        }))
    }

    /// After `CREATE [UNIQUE] INDEX`.
    fn create_index(&mut self, unique: bool) -> Result<Statement> {
        let name = self.name("index name")?;
        self.expect_keyword(Keyword::On)?;
        let table = self.name("table name")?;
        self.expect(&TokenKind::LParen, "'('")?;
        let columns = self.comma_list(|p| p.name("column name"))?;
        self.expect(&TokenKind::RParen, "',' or ')'")?;
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
        })
    }

    fn drop(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Drop)?;
        if self.eat_word("index") {
            let name = self.name("index name")?;
            return Ok(Statement::DropIndex { name });
        }
        if self.eat_word("user") {
            let name = self.name("user name")?;
            return Ok(Statement::DropUser { name });
        }
        for (word, what) in [
            ("view", Defined::View),
            ("trigger", Defined::Trigger),
            ("function", Defined::Function),
        ] {
            if self.eat_word(word) {
                let name = self.name(&format!("{word} name"))?;
                return Ok(Statement::DropDefinition { what, name });
            }
        }
        if !self.eat_keyword(Keyword::Table) {
            return Err(self.unexpected("TABLE, INDEX, VIEW, TRIGGER, FUNCTION or USER"));
        }
        let name = self.name("table name")?;
        Ok(Statement::DropTable { name })
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Insert)?;
        self.expect_keyword(Keyword::Into)?;
        let table = self.name("table name")?;
        let columns = if self.eat(&TokenKind::LParen) {
            let columns = self.comma_list(|p| p.name("column name"))?;
            self.expect(&TokenKind::RParen, "',' or ')'")?;
            Some(columns)
        } else {
            None
        };
        // INSERT ... SELECT (Phase 4b part 3, decision D7).
        if self.at_keyword(Keyword::Select) {
            let select = Box::new(self.select()?);
            return Ok(Statement::Insert {
                table,
                columns,
                source: InsertSource::Select(select),
            });
        }
        if !self.eat_keyword(Keyword::Values) {
            return Err(self.unexpected(if columns.is_none() {
                "'(', VALUES or SELECT"
            } else {
                "VALUES or SELECT"
            }));
        }
        let rows = self.comma_list(|p| {
            p.expect(&TokenKind::LParen, "'('")?;
            let row = p.comma_list(Parser::expr)?;
            p.expect(&TokenKind::RParen, "',' or ')'")?;
            Ok(row)
        })?;
        Ok(Statement::Insert {
            table,
            columns,
            source: InsertSource::Values(rows),
        })
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_keyword(Keyword::Select)?;
        let items = if self.eat(&TokenKind::Star) {
            vec![SelectItem::Wildcard]
        } else {
            self.comma_list(|p| {
                if p.at(&TokenKind::Star) {
                    let pos = p.pos();
                    return Err(Error::Syntax(format!(
                        "{pos}: '*' must be the whole select list"
                    )));
                }
                // `t.*`: every column of one table.
                if let TokenKind::Ident(table) = &p.peek().kind {
                    if p.next_is(&TokenKind::Dot) && p.nth_is(2, &TokenKind::Star) {
                        let table = table.clone();
                        p.advance();
                        p.advance();
                        p.advance();
                        return Ok(SelectItem::TableWildcard(table));
                    }
                }
                let expr = p.expr()?;
                let alias = if p.eat_keyword(Keyword::As) {
                    Some(p.name("a name after AS")?)
                } else {
                    None
                };
                Ok(SelectItem::Expr { expr, alias })
            })?
        };
        if self.at(&TokenKind::Comma) {
            let pos = self.pos();
            return Err(Error::Syntax(format!(
                "{pos}: '*' must be the whole select list"
            )));
        }
        self.expect_keyword(Keyword::From)?;
        let from = self.tables_and_joins()?;
        let filter = self.where_clause()?;
        let mut group_by = Vec::new();
        if self.eat_keyword(Keyword::Group) {
            self.expect_keyword(Keyword::By)?;
            group_by = self.comma_list(Parser::column_ref)?;
        }
        let having = if self.eat_keyword(Keyword::Having) {
            Some(self.expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_keyword(Keyword::Order) {
            self.expect_keyword(Keyword::By)?;
            order_by = self.comma_list(|p| {
                let column = p.column_ref()?;
                let descending = if p.eat_keyword(Keyword::Desc) {
                    true
                } else {
                    p.eat_keyword(Keyword::Asc);
                    false
                };
                Ok(OrderBy { column, descending })
            })?;
        }
        let limit = if self.eat_keyword(Keyword::Limit) {
            match self.peek().kind {
                TokenKind::Integer(n) => {
                    self.advance();
                    Some(n)
                }
                TokenKind::Value(Literal::Integer(n)) if n >= 0 => {
                    self.advance();
                    Some(n as u64)
                }
                _ => return Err(self.unexpected("a whole number after LIMIT")),
            }
        } else {
            None
        };
        Ok(Select {
            items,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
        })
    }

    /// `table_ref join*` (Phase 4b part 2). Joins read left to right.
    fn tables_and_joins(&mut self) -> Result<FromClause> {
        let table = self.table_ref()?;
        let mut joins = Vec::new();
        loop {
            let pos = self.pos();
            if self.at(&TokenKind::Comma) {
                return Err(Error::Syntax(format!(
                    "{pos}: tables in FROM cannot be separated by ','; \
                     write CROSS JOIN, or JOIN ... ON"
                )));
            }
            let kind = if self.eat_keyword(Keyword::Cross) {
                self.expect_keyword(Keyword::Join)?;
                None
            } else if self.eat_keyword(Keyword::Left) {
                self.eat_keyword(Keyword::Outer);
                self.expect_keyword(Keyword::Join)?;
                Some(true)
            } else if self.eat_keyword(Keyword::Inner) {
                self.expect_keyword(Keyword::Join)?;
                Some(false)
            } else if self.eat_keyword(Keyword::Join) {
                Some(false)
            } else {
                return Ok(FromClause { table, joins });
            };
            // Counting the first table: at most MAX_JOIN_TABLES in all.
            if joins.len() + 2 > MAX_JOIN_TABLES {
                return Err(Error::Syntax(format!(
                    "{pos}: too many tables in FROM (at most {MAX_JOIN_TABLES})"
                )));
            }
            let joined = self.table_ref()?;
            let kind = match kind {
                None => {
                    if self.at_keyword(Keyword::On) {
                        let pos = self.pos();
                        return Err(Error::Syntax(format!(
                            "{pos}: CROSS JOIN takes no ON condition; use JOIN ... ON"
                        )));
                    }
                    JoinKind::Cross
                }
                Some(left) => {
                    self.expect_keyword(Keyword::On)?;
                    let on = self.expr()?;
                    if left {
                        JoinKind::Left(on)
                    } else {
                        JoinKind::Inner(on)
                    }
                }
            };
            joins.push(Join {
                kind,
                table: joined,
            });
        }
    }

    /// `name`, `name alias` or `name AS alias`.
    fn table_ref(&mut self) -> Result<TableRef> {
        let name = self.name("table name")?;
        // Join kinds RustDB does not have would otherwise read as an alias and then a
        // plain JOIN: `a RIGHT JOIN b` as `a AS right JOIN b`, silently an INNER JOIN.
        // They are refused by name instead (the words stay usable as names, so they
        // are not reserved), with or without an alias before them.
        let alias = if self.eat_keyword(Keyword::As) {
            Some(self.name("a table alias after AS")?)
        } else if let (TokenKind::Ident(alias), None) =
            (&self.peek().kind, self.unsupported_join(0))
        {
            // A name right after the alias is never valid. Most likely the "alias"
            // is a misspelled keyword (`FROM p WHER id = 1`): say so at that word,
            // not at the name after it.
            let name_follows = matches!(
                self.tokens.get(self.at + 1),
                Some(t) if matches!(t.kind, TokenKind::Ident(_))
            );
            if name_follows && self.unsupported_join(1).is_none() {
                return Err(Error::Syntax(format!(
                    "{}: unexpected name {alias} after table {name} (a misspelled keyword?)",
                    self.pos()
                )));
            }
            let alias = alias.clone();
            self.advance();
            Some(alias)
        } else {
            None
        };
        if let Some(message) = self.unsupported_join(0) {
            return Err(Error::Syntax(format!("{}: {message}", self.pos())));
        }
        Ok(TableRef { name, alias })
    }

    /// If the token `n` places ahead is a join form RustDB does not have (RIGHT, FULL
    /// or NATURAL before JOIN or OUTER, or USING before `(`), the message refusing it.
    fn unsupported_join(&self, n: usize) -> Option<&'static str> {
        let Some(TokenKind::Ident(word)) = self.tokens.get(self.at + n).map(|t| &t.kind) else {
            return None;
        };
        let join_follows = self.nth_is(n + 1, &TokenKind::Keyword(Keyword::Join))
            || self.nth_is(n + 1, &TokenKind::Keyword(Keyword::Outer));
        match word.as_str() {
            "right" if join_follows => Some(
                "RIGHT JOIN is not supported: put the two tables the other way round and \
                 use LEFT JOIN",
            ),
            "full" if join_follows => Some("FULL JOIN is not supported yet"),
            "natural" if join_follows => {
                Some("NATURAL JOIN is not supported: use JOIN ... ON with the columns")
            }
            "using" if self.nth_is(n + 1, &TokenKind::LParen) => {
                Some("USING (...) is not supported yet: use ON a.x = b.x")
            }
            _ => None,
        }
    }

    /// `name` or `table.name`, in GROUP BY and ORDER BY.
    fn column_ref(&mut self) -> Result<ColumnRef> {
        let first = self.name("column name")?;
        if self.eat(&TokenKind::Dot) {
            let column = self.name("column name after '.'")?;
            return Ok(ColumnRef {
                table: Some(first),
                column,
            });
        }
        Ok(ColumnRef {
            table: None,
            column: first,
        })
    }

    fn update(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Update)?;
        let table = self.name("table name")?;
        self.expect_keyword(Keyword::Set)?;
        let assignments = self.comma_list(|p| {
            let column = p.name("column name")?;
            p.expect(&TokenKind::Eq, "'='")?;
            Ok((column, p.expr()?))
        })?;
        let filter = self.where_clause()?;
        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_keyword(Keyword::Delete)?;
        self.expect_keyword(Keyword::From)?;
        let table = self.name("table name")?;
        let filter = self.where_clause()?;
        Ok(Statement::Delete { table, filter })
    }

    fn where_clause(&mut self) -> Result<Option<Expr>> {
        if self.eat_keyword(Keyword::Where) {
            Ok(Some(self.expr()?))
        } else {
            Ok(None)
        }
    }

    // ----- expressions, lowest precedence first -----
    //
    // Each method returns a `Node`: the expression and the depth of its tree. Three
    // guards keep deep input from overflowing the stack (an overflow aborts the
    // process; it cannot be caught like a panic):
    // - `brackets` counts the brackets the parser is inside of right now. Each one
    //   re-enters all eight methods below, so this limit is small.
    // - `unary_nesting` counts the NOT and minus signs it is inside of. Each costs
    //   one call. Every one also adds a level to the tree, so its limit is the tree
    //   limit and it rejects nothing the tree check would accept.
    // - `Node::depth` bounds the finished tree. A long chain like `1 + 1 + ...` is
    //   parsed by a loop, but its tree is as deep as the chain is long, and printing,
    //   comparing or dropping a tree recurses once per level.

    fn expr(&mut self) -> Result<Expr> {
        Ok(self.or()?.expr)
    }

    fn or(&mut self) -> Result<Node> {
        let mut left = self.and()?;
        loop {
            let pos = self.pos();
            if !self.eat_keyword(Keyword::Or) {
                return Ok(left);
            }
            let right = self.and()?;
            left = binary(pos, BinaryOp::Or, left, right)?;
        }
    }

    fn and(&mut self) -> Result<Node> {
        let mut left = self.not()?;
        loop {
            let pos = self.pos();
            if !self.eat_keyword(Keyword::And) {
                return Ok(left);
            }
            let right = self.not()?;
            left = binary(pos, BinaryOp::And, left, right)?;
        }
    }

    fn not(&mut self) -> Result<Node> {
        let pos = self.pos();
        if !self.eat_keyword(Keyword::Not) {
            return self.comparison();
        }
        self.enter_unary(pos)?;
        let operand = self.not()?;
        self.unary_nesting -= 1;
        unary(pos, UnaryOp::Not, operand)
    }

    fn comparison(&mut self) -> Result<Node> {
        let left = self.additive()?;
        let pos = self.pos();
        let node = if let Some(op) = self.comparison_op() {
            self.advance();
            let right = self.additive()?;
            binary(pos, op, left, right)?
        } else if self.eat_keyword(Keyword::Is) {
            let negated = self.eat_keyword(Keyword::Not);
            self.expect_keyword(Keyword::Null)?;
            let depth = left.depth + 1;
            node(
                pos,
                depth,
                Expr::IsNull {
                    expr: Box::new(left.expr),
                    negated,
                },
            )?
        } else if self.at_in() {
            self.in_set(pos, left)?
        } else {
            return Ok(left);
        };
        if self.comparison_op().is_some() || self.at_keyword(Keyword::Is) || self.at_in() {
            let pos = self.pos();
            return Err(Error::Syntax(format!(
                "{pos}: comparisons cannot be chained; use AND, or parentheses"
            )));
        }
        Ok(node)
    }

    /// Whether `IN` or `NOT IN` comes next.
    fn at_in(&self) -> bool {
        self.at_keyword(Keyword::In)
            || (self.at_keyword(Keyword::Not) && self.next_is(&TokenKind::Keyword(Keyword::In)))
    }

    /// `[NOT] IN ( select )` or `[NOT] IN ( or (, or)* )` after `left`, with the
    /// parser at NOT or IN (at `pos`).
    fn in_set(&mut self, pos: Pos, left: Node) -> Result<Node> {
        let negated = self.eat_keyword(Keyword::Not);
        self.expect_keyword(Keyword::In)?;
        if !self.at(&TokenKind::LParen) {
            return Err(self.unexpected("'(' after IN"));
        }
        let (set, set_depth) = if self.next_is(&TokenKind::Keyword(Keyword::Select)) {
            let (select, depth) = self.subquery()?;
            (InSet::Subquery(select), depth)
        } else {
            let open = self.pos();
            self.advance();
            self.enter_bracket(open)?;
            let values = self.comma_list(Parser::or)?;
            self.brackets -= 1;
            self.expect(&TokenKind::RParen, "',' or ')'")?;
            let depth = values.iter().map(|v| v.depth).max().unwrap_or(0);
            (
                InSet::List(values.into_iter().map(|v| v.expr).collect()),
                depth,
            )
        };
        node(
            pos,
            1 + left.depth.max(set_depth),
            Expr::In {
                expr: Box::new(left.expr),
                set,
                negated,
            },
        )
    }

    /// `( select )`, with the parser at `(` and SELECT next: the subquery and its
    /// depth as a node (one level plus its deepest expression).
    fn subquery(&mut self) -> Result<(Box<Select>, usize)> {
        let open = self.pos();
        self.advance();
        self.enter_bracket(open)?;
        self.subqueries += 1;
        if self.subqueries > MAX_SUBQUERY_DEPTH {
            return Err(Error::Syntax(format!(
                "{open}: subqueries are nested too deeply (at most {MAX_SUBQUERY_DEPTH})"
            )));
        }
        let select = self.select()?;
        self.subqueries -= 1;
        self.brackets -= 1;
        self.expect(&TokenKind::RParen, "')' after the subquery")?;
        let depth = 1 + select_depth(&select);
        Ok((Box::new(select), depth))
    }

    /// Steps into a bracket at `pos`.
    fn enter_bracket(&mut self, pos: Pos) -> Result<()> {
        self.brackets += 1;
        if self.brackets > MAX_BRACKET_DEPTH {
            return Err(Error::Syntax(format!(
                "{pos}: brackets are nested too deeply (at most {MAX_BRACKET_DEPTH})"
            )));
        }
        Ok(())
    }

    fn comparison_op(&self) -> Option<BinaryOp> {
        Some(match self.peek().kind {
            TokenKind::Eq => BinaryOp::Eq,
            TokenKind::NotEq => BinaryOp::NotEq,
            TokenKind::Lt => BinaryOp::Lt,
            TokenKind::LtEq => BinaryOp::LtEq,
            TokenKind::Gt => BinaryOp::Gt,
            TokenKind::GtEq => BinaryOp::GtEq,
            _ => return None,
        })
    }

    fn additive(&mut self) -> Result<Node> {
        let mut left = self.term()?;
        loop {
            let pos = self.pos();
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => return Ok(left),
            };
            self.advance();
            let right = self.term()?;
            left = binary(pos, op, left, right)?;
        }
    }

    fn term(&mut self) -> Result<Node> {
        let mut left = self.unary()?;
        loop {
            let pos = self.pos();
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                _ => return Ok(left),
            };
            self.advance();
            let right = self.unary()?;
            left = binary(pos, op, left, right)?;
        }
    }

    /// `-` followed directly by a number is a negative literal (so the smallest
    /// INTEGER, -9223372036854775808, can be written); otherwise it is arithmetic
    /// minus.
    fn unary(&mut self) -> Result<Node> {
        if !self.at(&TokenKind::Minus) {
            return self.primary();
        }
        let pos = self.pos();
        self.advance();
        if let TokenKind::Integer(n) = self.peek().kind {
            self.advance();
            return match 0i64.checked_sub_unsigned(n) {
                Some(v) => Ok(Node::leaf(Expr::Literal(Literal::Integer(v)))),
                None => Err(Error::Syntax(format!(
                    "{pos}: integer is too small (INTEGER is 64-bit)"
                ))),
            };
        }
        if let TokenKind::Real(r) = self.peek().kind {
            self.advance();
            let negative = Real::new(-r.get()).expect("as finite as before");
            return Ok(Node::leaf(Expr::Literal(Literal::Real(negative))));
        }
        self.enter_unary(pos)?;
        let operand = self.unary()?;
        self.unary_nesting -= 1;
        unary(pos, UnaryOp::Neg, operand)
    }

    fn primary(&mut self) -> Result<Node> {
        let token = self.peek().clone();
        let expr = match token.kind {
            TokenKind::Integer(n) => match i64::try_from(n) {
                Ok(v) => Expr::Literal(Literal::Integer(v)),
                Err(_) => {
                    return Err(Error::Syntax(format!(
                        "{}: integer is too large (INTEGER is 64-bit)",
                        token.pos
                    )))
                }
            },
            TokenKind::Real(r) => Expr::Literal(Literal::Real(r)),
            TokenKind::Value(value) => Expr::Literal(value),
            TokenKind::String(s) => Expr::Literal(Literal::Text(s)),
            TokenKind::Keyword(Keyword::True) => Expr::Literal(Literal::Boolean(true)),
            TokenKind::Keyword(Keyword::False) => Expr::Literal(Literal::Boolean(false)),
            TokenKind::Keyword(Keyword::Null) => Expr::Literal(Literal::Null),
            TokenKind::Ident(name) if self.next_is(&TokenKind::LParen) => {
                return self.call(name, token.pos);
            }
            TokenKind::Ident(_) if self.next_is(&TokenKind::Dot) => {
                if self.nth_is(2, &TokenKind::Star) {
                    return Err(Error::Syntax(format!(
                        "{}: table.* is only allowed as an item of the select list",
                        token.pos
                    )));
                }
                return Ok(Node::leaf(Expr::Column(self.column_ref()?)));
            }
            TokenKind::Ident(name) => Expr::Column(ColumnRef {
                table: None,
                column: name,
            }),
            TokenKind::LParen if self.next_is(&TokenKind::Keyword(Keyword::Select)) => {
                let (select, depth) = self.subquery()?;
                return node(token.pos, depth, Expr::Subquery(select));
            }
            TokenKind::LParen => {
                self.advance();
                self.enter_bracket(token.pos)?;
                let inner = self.or()?;
                self.brackets -= 1;
                self.expect(&TokenKind::RParen, "')'")?;
                return Ok(inner);
            }
            TokenKind::Keyword(Keyword::Exists) => {
                self.advance();
                if !self.at(&TokenKind::LParen) {
                    return Err(self.unexpected("'(' after EXISTS"));
                }
                if !self.next_is(&TokenKind::Keyword(Keyword::Select)) {
                    self.advance();
                    return Err(self.unexpected("SELECT (EXISTS takes a subquery)"));
                }
                let (select, depth) = self.subquery()?;
                return node(token.pos, depth, Expr::Exists(select));
            }
            // NOT binds more loosely than comparisons and arithmetic, so it cannot
            // be their operand without brackets. Say so instead of "expected an
            // expression, found NOT", which reads as if NOT b were not one.
            TokenKind::Keyword(Keyword::Not) => {
                return Err(Error::Syntax(format!(
                    "{}: NOT here needs brackets, as in a = (NOT b)",
                    token.pos
                )))
            }
            _ => return Err(self.unexpected("an expression")),
        };
        self.advance();
        Ok(Node::leaf(expr))
    }

    /// Whether the token after the current one is `kind`.
    fn next_is(&self, kind: &TokenKind) -> bool {
        self.nth_is(1, kind)
    }

    /// Whether the token `n` places after the current one is `kind`.
    fn nth_is(&self, n: usize, kind: &TokenKind) -> bool {
        self.tokens
            .get(self.at + n)
            .is_some_and(|t| &t.kind == kind)
    }

    /// `name ( * )` or `name ( [expr, ...] )`, with the parser at `name`. The
    /// call's bracket counts against the bracket limit like any other, because its
    /// arguments re-enter the expression methods the same way.
    fn call(&mut self, name: String, pos: Pos) -> Result<Node> {
        self.advance(); // name
        self.advance(); // (
        self.enter_bracket(pos)?;
        if name == "cast" {
            let inner = self.or()?;
            self.expect_keyword(Keyword::As)?;
            let to = self.type_name()?;
            self.brackets -= 1;
            self.expect(&TokenKind::RParen, "')'")?;
            let expr = Box::new(inner.expr);
            return node(pos, 1 + inner.depth, Expr::Cast { expr, to });
        }
        let (args, depth) = if self.eat(&TokenKind::Star) {
            if !self.at(&TokenKind::RParen) {
                return Err(self.unexpected("')' (* stands alone, as in COUNT(*))"));
            }
            (CallArgs::Star, 1)
        } else if self.at(&TokenKind::RParen) {
            (CallArgs::List(Vec::new()), 1)
        } else {
            let nodes = self.comma_list(Parser::or)?;
            let depth = 1 + nodes.iter().map(|n| n.depth).max().unwrap_or(0);
            (
                CallArgs::List(nodes.into_iter().map(|n| n.expr).collect()),
                depth,
            )
        };
        self.brackets -= 1;
        self.expect(&TokenKind::RParen, "',' or ')'")?;
        node(pos, depth, Expr::Call { name, args })
    }

    /// Steps into a NOT or minus sign at `pos`. A chain of `k` of them over one value
    /// is a tree of depth `k + 1`, so `k` may be at most the tree limit minus one.
    fn enter_unary(&mut self, pos: Pos) -> Result<()> {
        self.unary_nesting += 1;
        if self.unary_nesting >= MAX_EXPRESSION_DEPTH {
            return Err(too_deep(pos));
        }
        Ok(())
    }
}

/// An expression and the depth of its tree (a literal or a name is 1).
struct Node {
    expr: Expr,
    depth: usize,
}

impl Node {
    fn leaf(expr: Expr) -> Node {
        Node { expr, depth: 1 }
    }
}

/// The depth of `expr`'s tree, counted as the parser counts it (a subquery is one
/// level plus its deepest expression). Only called on trees the parser has already
/// checked, so the recursion is bounded by the depth limit.
fn expr_depth(expr: &Expr) -> usize {
    match expr {
        Expr::Literal(_) | Expr::Column(_) => 1,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            1 + expr_depth(expr)
        }
        Expr::Binary { left, right, .. } => 1 + expr_depth(left).max(expr_depth(right)),
        Expr::Call { args, .. } => match args {
            CallArgs::Star => 1,
            CallArgs::List(args) => 1 + args.iter().map(expr_depth).max().unwrap_or(0),
        },
        Expr::Subquery(select) | Expr::Exists(select) => 1 + select_depth(select),
        Expr::In { expr, set, .. } => {
            let set = match set {
                InSet::Subquery(select) => 1 + select_depth(select),
                InSet::List(values) => values.iter().map(expr_depth).max().unwrap_or(0),
            };
            1 + expr_depth(expr).max(set)
        }
    }
}

/// The depth of the deepest expression in a SELECT (0 if it has none).
fn select_depth(select: &Select) -> usize {
    let items = select.items.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    let ons = select
        .from
        .joins
        .iter()
        .filter_map(|join| match &join.kind {
            JoinKind::Inner(on) | JoinKind::Left(on) => Some(on),
            JoinKind::Cross => None,
        });
    items
        .chain(ons)
        .chain(select.filter.iter())
        .chain(select.having.iter())
        .map(expr_depth)
        .max()
        .unwrap_or(0)
}

fn too_deep(pos: Pos) -> Error {
    Error::Syntax(format!(
        "{pos}: expression is nested too deeply (at most {MAX_EXPRESSION_DEPTH} levels)"
    ))
}

/// A new node of `depth`, or an error at `pos` (its operator) if that is too deep.
fn node(pos: Pos, depth: usize, expr: Expr) -> Result<Node> {
    if depth > MAX_EXPRESSION_DEPTH {
        return Err(too_deep(pos));
    }
    Ok(Node { expr, depth })
}

fn binary(pos: Pos, op: BinaryOp, left: Node, right: Node) -> Result<Node> {
    let depth = 1 + left.depth.max(right.depth);
    node(
        pos,
        depth,
        Expr::Binary {
            op,
            left: Box::new(left.expr),
            right: Box::new(right.expr),
        },
    )
}

fn unary(pos: Pos, op: UnaryOp, operand: Node) -> Result<Node> {
    let depth = 1 + operand.depth;
    node(
        pos,
        depth,
        Expr::Unary {
            op,
            expr: Box::new(operand.expr),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> Statement {
        let mut statements = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(statements.len(), 1, "{sql}");
        statements.remove(0)
    }

    fn error(sql: &str) -> String {
        let err = parse(sql).unwrap_err();
        assert!(matches!(err, Error::Syntax(_)), "{err}");
        err.to_string()
    }

    fn expr(sql: &str) -> Expr {
        parse_expression(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// Parses, prints, parses again: the tree must not change.
    fn round_trip(sql: &str) -> String {
        let first = one(sql);
        let printed = first.to_string();
        let second = one(&printed);
        assert_eq!(first, second, "{sql} printed as {printed}");
        printed
    }

    fn col(name: &str) -> Expr {
        Expr::Column(name.into())
    }

    fn int(n: i64) -> Expr {
        Expr::Literal(Literal::Integer(n))
    }

    fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    #[test]
    fn values_are_values_whatever_is_in_them() {
        let evil = "x'); DROP TABLE t; --";
        let statements = parse_with(
            "INSERT INTO t VALUES (?, ?, -?); SELECT ? FROM t WHERE a = ? LIMIT ?",
            &[
                Literal::Text(evil.into()),
                Literal::Null,
                Literal::Integer(5),
                Literal::Boolean(true),
                Literal::Text("?".into()),
                Literal::Integer(3),
            ],
        )
        .unwrap();
        assert_eq!(statements.len(), 2);
        let printed = statements[0].to_string();
        assert!(
            printed.contains("'x''); DROP TABLE t; --', NULL"),
            "{printed}"
        );
        let printed = statements[1].to_string();
        assert!(
            printed.contains("a = '?'") && printed.ends_with("LIMIT 3"),
            "{printed}"
        );

        for (sql, values, why) in [
            ("SELECT ?", vec![], "1 places for values (?), and 0 values"),
            (
                "SELECT 1",
                vec![Literal::Null],
                "0 places for values (?), and 1 values",
            ),
            ("SELECT '?' -- ?", vec![Literal::Null], "0 places"),
            (
                "SELECT 1 FROM t LIMIT ?",
                vec![Literal::Integer(-1)],
                "whole number",
            ),
            // A value cannot be a name.
            (
                "SELECT 1 FROM ?",
                vec![Literal::Text("t".into())],
                "table name",
            ),
        ] {
            let err = parse_with(sql, &values).unwrap_err().to_string();
            assert!(err.contains(why), "{sql}: {err}");
        }
    }

    #[test]
    fn create_table_with_constraints() {
        let s = one("CREATE TABLE users (id INTEGER PRIMARY KEY, name Text NOT NULL, ok boolean)");
        assert_eq!(
            s,
            Statement::CreateTable {
                name: "users".into(),
                columns: vec![
                    ColumnDef {
                        name: "id".into(),
                        data_type: TypeName::Integer,
                        not_null: false,
                        primary_key: true
                    },
                    ColumnDef {
                        name: "name".into(),
                        data_type: TypeName::Text,
                        not_null: true,
                        primary_key: false
                    },
                    ColumnDef {
                        name: "ok".into(),
                        data_type: TypeName::Boolean,
                        not_null: false,
                        primary_key: false
                    },
                ]
            }
        );
        // Both constraints, either order; a type name may also name a column.
        let s =
            one("CREATE TABLE t (a INTEGER PRIMARY KEY NOT NULL, text TEXT NOT NULL PRIMARY KEY)");
        let Statement::CreateTable { columns, .. } = s else {
            panic!()
        };
        assert!(columns.iter().all(|c| c.not_null && c.primary_key));
        assert_eq!(columns[1].name, "text");
    }

    #[test]
    fn create_table_errors() {
        assert!(error("CREATE TABLE t ()").contains("1:17: expected column name, found ')'"));
        assert!(error("CREATE TABLE t (a VARCHAR)").contains("expected a type"));
        assert!(error("CREATE TABLE t (a INTEGER NOT NULL NOT NULL)")
            .contains("NOT NULL is given twice"));
        assert!(error("CREATE TABLE t (a INTEGER PRIMARY KEY PRIMARY KEY)")
            .contains("PRIMARY KEY is given twice"));
        assert!(error("CREATE TABLE t (a INTEGER NOT)").contains("expected NULL"));
        assert!(
            error("CREATE TABLE t (a INTEGER").contains("expected ',' or ')', found end of input")
        );
        assert!(error("CREATE TABLE select (a INTEGER)").contains("SELECT is a reserved word"));
        assert!(error("CREATE THING v").contains("FULLTEXT INDEX, VIEW, TRIGGER, FUNCTION, USER"));
    }

    #[test]
    fn create_database_and_drop_table() {
        assert_eq!(
            one("create database Shop;"),
            Statement::CreateDatabase {
                name: "shop".into()
            }
        );
        assert_eq!(
            one("DROP TABLE users"),
            Statement::DropTable {
                name: "users".into()
            }
        );
        assert!(error("DROP users").contains("expected TABLE"));
    }

    #[test]
    fn insert_forms() {
        assert_eq!(
            one("INSERT INTO t VALUES (1, 'a', NULL), (-2, 'b', TRUE)"),
            Statement::Insert {
                table: "t".into(),
                columns: None,
                source: InsertSource::Values(vec![
                    vec![
                        int(1),
                        Expr::Literal(Literal::Text("a".into())),
                        Expr::Literal(Literal::Null)
                    ],
                    vec![
                        int(-2),
                        Expr::Literal(Literal::Text("b".into())),
                        Expr::Literal(Literal::Boolean(true))
                    ],
                ])
            }
        );
        let Statement::Insert {
            columns,
            source: InsertSource::Values(rows),
            ..
        } = one("INSERT INTO t (b, a) VALUES (1 + 1, a)")
        else {
            panic!()
        };
        assert_eq!(columns, Some(vec!["b".into(), "a".into()]));
        assert_eq!(
            rows[0][1],
            col("a"),
            "the binder rejects names in VALUES, not the parser"
        );
        assert!(error("INSERT t VALUES (1)").contains("expected INTO"));
        assert!(error("INSERT INTO t (1)").contains("expected column name, found number 1"));
        assert!(error("INSERT INTO t VALUES ()").contains("expected an expression, found ')'"));
        assert!(error("INSERT INTO t VALUE (1)").contains("expected '(', VALUES or SELECT"));
        assert!(error("INSERT INTO t (a) (1)").contains("expected VALUES or SELECT"));
        assert!(error("INSERT INTO t SELECT").contains("expected an expression"));
    }

    #[test]
    fn select_all_clauses() {
        let Statement::Select(s) =
            one("SELECT id, name AS n, id * 2 FROM users WHERE id > 1 ORDER BY name DESC, id ASC LIMIT 10")
        else {
            panic!()
        };
        assert_eq!(s.from, FromClause::table("users"));
        assert_eq!(s.items.len(), 3);
        assert_eq!(
            s.items[1],
            SelectItem::Expr {
                expr: col("name"),
                alias: Some("n".into())
            }
        );
        assert_eq!(s.filter, Some(binary(BinaryOp::Gt, col("id"), int(1))));
        assert_eq!(
            s.order_by,
            vec![
                OrderBy {
                    column: "name".into(),
                    descending: true
                },
                OrderBy {
                    column: "id".into(),
                    descending: false
                }
            ]
        );
        assert_eq!(s.limit, Some(10));

        let Statement::Select(s) = one("SELECT * FROM t") else {
            panic!()
        };
        assert_eq!(s.items, vec![SelectItem::Wildcard]);
        assert_eq!((s.filter, s.order_by.len(), s.limit), (None, 0, None));
    }

    #[test]
    fn select_errors() {
        assert!(error("SELECT id, * FROM t").contains("'*' must be the whole select list"));
        assert!(error("SELECT *, id FROM t").contains("'*' must be the whole select list"));
        assert!(error("SELECT id WHERE id = 1").contains("1:11: expected FROM, found WHERE"));
        assert!(error("SELECT id FROM t LIMIT -1").contains("expected a whole number after LIMIT"));
        assert!(error("SELECT id FROM t LIMIT 1 + 1").contains("expected ';' or end of input"));
        assert!(error("SELECT id FROM t ORDER id").contains("expected BY"));
        assert!(error("SELECT id FROM t ORDER BY id * 2").contains("expected ';' or end of input"));
        assert!(error("SELECT id AS FROM t").contains("expected a name after AS, found FROM"));
        assert!(error("SELECT FROM t").contains("expected an expression, found FROM"));
    }

    #[test]
    fn update_and_delete() {
        assert_eq!(
            one("UPDATE t SET a = a + 1, b = NULL WHERE a < 5"),
            Statement::Update {
                table: "t".into(),
                assignments: vec![
                    ("a".into(), binary(BinaryOp::Add, col("a"), int(1))),
                    ("b".into(), Expr::Literal(Literal::Null))
                ],
                filter: Some(binary(BinaryOp::Lt, col("a"), int(5)))
            }
        );
        assert_eq!(
            one("DELETE FROM t"),
            Statement::Delete {
                table: "t".into(),
                filter: None
            }
        );
        assert!(error("UPDATE t SET a == 1").contains("expected an expression, found '='"));
        assert!(error("UPDATE t a = 1").contains("expected SET"));
        assert!(error("DELETE t").contains("expected FROM"));
    }

    #[test]
    fn several_statements() {
        assert_eq!(parse("").unwrap(), vec![]);
        assert_eq!(parse(" ; ;; -- nothing").unwrap(), vec![]);
        let all = parse("DROP TABLE a; DROP TABLE b;\nDROP TABLE c").unwrap();
        assert_eq!(all.len(), 3);
        assert!(error("DROP TABLE a DROP TABLE b")
            .contains("1:14: expected ';' or end of input, found DROP"));
        assert!(error("hello").contains("expected a statement"));
        assert!(error("WHERE x").contains("expected a statement"));
    }

    #[test]
    fn precedence() {
        // * before +, + before comparison, comparison before NOT, NOT before AND, AND before OR.
        assert_eq!(
            expr("1 + 2 * 3"),
            binary(BinaryOp::Add, int(1), binary(BinaryOp::Mul, int(2), int(3)))
        );
        assert_eq!(
            expr("a OR b AND NOT c = 1"),
            binary(
                BinaryOp::Or,
                col("a"),
                binary(
                    BinaryOp::And,
                    col("b"),
                    Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(binary(BinaryOp::Eq, col("c"), int(1)))
                    }
                )
            )
        );
        // Left-associative.
        assert_eq!(
            expr("10 - 3 - 2"),
            binary(
                BinaryOp::Sub,
                binary(BinaryOp::Sub, int(10), int(3)),
                int(2)
            )
        );
        assert_eq!(
            expr("8 / 4 * 2"),
            binary(BinaryOp::Mul, binary(BinaryOp::Div, int(8), int(4)), int(2))
        );
        // Parentheses override.
        assert_eq!(
            expr("(1 + 2) * 3"),
            binary(BinaryOp::Mul, binary(BinaryOp::Add, int(1), int(2)), int(3))
        );
        assert_eq!(
            expr("a + 1 IS NOT NULL"),
            Expr::IsNull {
                expr: Box::new(binary(BinaryOp::Add, col("a"), int(1))),
                negated: true
            }
        );
    }

    #[test]
    fn minus_and_integer_limits() {
        assert_eq!(expr("-5"), int(-5));
        assert_eq!(expr("-9223372036854775808"), int(i64::MIN));
        assert_eq!(expr("9223372036854775807"), int(i64::MAX));
        assert!(parse_expression("9223372036854775808")
            .unwrap_err()
            .to_string()
            .contains("too large"));
        assert!(parse_expression("-9223372036854775809")
            .unwrap_err()
            .to_string()
            .contains("too small"));
        assert_eq!(
            expr("-a"),
            Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(col("a"))
            }
        );
        assert_eq!(
            expr("- -5"),
            Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(int(-5))
            }
        );
        // `1 - 2` is subtraction, not 1 followed by -2.
        assert_eq!(expr("1 -2"), binary(BinaryOp::Sub, int(1), int(2)));
        // Unary minus binds tighter than *.
        assert_eq!(
            expr("-a * 2"),
            binary(
                BinaryOp::Mul,
                Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(col("a"))
                },
                int(2)
            )
        );
    }

    #[test]
    fn comparisons_do_not_chain() {
        assert!(parse_expression("a = b = c")
            .unwrap_err()
            .to_string()
            .contains("cannot be chained"));
        assert!(parse_expression("a < b IS NULL")
            .unwrap_err()
            .to_string()
            .contains("cannot be chained"));
        assert!(parse_expression("a IS NULL = TRUE")
            .unwrap_err()
            .to_string()
            .contains("cannot be chained"));
        // With parentheses it is fine.
        assert!(parse_expression("(a = b) = c").is_ok());
        assert!(parse_expression("a = b AND b = c").is_ok());
    }

    #[test]
    fn expression_errors() {
        assert!(parse_expression("(1 + 2")
            .unwrap_err()
            .to_string()
            .contains("expected ')'"));
        assert!(parse_expression("1 +")
            .unwrap_err()
            .to_string()
            .contains("expected an expression, found end of input"));
        assert!(parse_expression("a IS 1")
            .unwrap_err()
            .to_string()
            .contains("expected NULL"));
        assert!(parse_expression("1 2")
            .unwrap_err()
            .to_string()
            .contains("expected end of input, found number 2"));
    }

    #[test]
    fn statements_print_and_parse_back() {
        for (sql, printed) in [
            (
                "create table T (Id integer primary key, n text not null)",
                "CREATE TABLE t (id INTEGER PRIMARY KEY, n TEXT NOT NULL)",
            ),
            (
                "insert into t values (1,'it''s',null)",
                "INSERT INTO t VALUES (1, 'it''s', NULL)",
            ),
            (
                "insert into t (a) values (1), (-2)",
                "INSERT INTO t (a) VALUES (1), (-2)",
            ),
            (
                "select a as x, a*2 from t where not a<>1 order by a desc limit 3",
                "SELECT a AS x, a * 2 FROM t WHERE NOT a <> 1 ORDER BY a DESC LIMIT 3",
            ),
            (
                "update t set a = (a + 1) * 2 where a is not null",
                "UPDATE t SET a = (a + 1) * 2 WHERE a IS NOT NULL",
            ),
            (
                "delete from t where (a or b) and c",
                "DELETE FROM t WHERE (a OR b) AND c",
            ),
            (
                "select * from t where a - (b - c) = 10 - b - c",
                "SELECT * FROM t WHERE a - (b - c) = 10 - b - c",
            ),
            (
                "select -a, -(1), - -5, -(a+1) from t",
                "SELECT -a, -(1), - -5, -(a + 1) from t",
            ),
            ("drop table t", "DROP TABLE t"),
            ("create database d", "CREATE DATABASE d"),
            (
                "create unique index By_Name on T (Name, City)",
                "CREATE UNIQUE INDEX by_name ON t (name, city)",
            ),
            ("create index i on t(a)", "CREATE INDEX i ON t (a)"),
            ("drop index i", "DROP INDEX i"),
            ("reindex t", "REINDEX t"),
            ("analyze", "ANALYZE"),
            ("analyze t;", "ANALYZE t"),
            ("select analyze from analyze", "SELECT analyze FROM analyze"),
            (
                "explain select a from t where a = 1",
                "EXPLAIN SELECT a FROM t WHERE a = 1",
            ),
            ("explain delete from t", "EXPLAIN DELETE FROM t"),
            (
                "explain analyze select a from t",
                "EXPLAIN ANALYZE SELECT a FROM t",
            ),
            // The new words are not reserved.
            (
                "create index index on index (index, unique)",
                "CREATE INDEX index ON index (index, unique)",
            ),
            (
                "select explain, reindex from index",
                "SELECT explain, reindex FROM index",
            ),
        ] {
            assert_eq!(
                round_trip(sql).to_lowercase(),
                printed.to_lowercase(),
                "{sql}"
            );
        }
    }

    #[test]
    fn transaction_statements() {
        for (sql, expected) in [
            ("begin", Statement::Begin),
            ("BEGIN TRANSACTION", Statement::Begin),
            ("start transaction", Statement::Begin),
            ("commit", Statement::Commit),
            ("Commit Transaction", Statement::Commit),
            ("end", Statement::Commit),
            ("rollback", Statement::Rollback),
            ("rollback transaction", Statement::Rollback),
        ] {
            assert_eq!(one(sql), expected, "{sql}");
            assert_eq!(round_trip(sql), expected.to_string());
        }
        let all = parse("BEGIN; INSERT INTO t VALUES (1); COMMIT;").unwrap();
        assert_eq!(all.len(), 3);
        assert!(all[0].is_transaction_control() && all[2].is_transaction_control());
        assert!(!all[1].is_transaction_control() && !all[1].is_read_only());
        assert!(one("select a from t").is_read_only());
        // The words stay usable as names.
        assert_eq!(
            round_trip("select begin, end, commit from transaction").to_lowercase(),
            "select begin, end, commit from transaction"
        );
        for (sql, error) in [
            ("start", "expected TRANSACTION, found end of input"),
            ("start work", "expected TRANSACTION, found name work"),
            ("begin work", "expected ';' or end of input"),
            ("commit now", "expected ';' or end of input"),
        ] {
            let e = parse(sql).unwrap_err().to_string();
            assert!(e.contains(error), "{sql}: {e}");
        }
    }

    #[test]
    fn index_statement_errors() {
        for (sql, expected) in [
            ("create unique table t (a integer)", "1:15: expected INDEX, found TABLE"),
            ("create index on t (a)", "expected index name, found ON"),
            ("create index i t (a)", "1:16: expected ON, found name t"),
            ("create index i on t", "expected '('"),
            ("create index i on t ()", "expected column name, found ')'"),
            ("create index i on t (a b)", "expected ',' or ')'"),
            ("create view v", "expected AS, found end of input"),
            ("drop index", "expected index name, found end of input"),
            ("drop thing v", "expected TABLE, INDEX, VIEW, TRIGGER, FUNCTION or USER"),
            ("reindex", "expected table name"),
            ("reindex select", "SELECT is a reserved word"),
            ("explain", "expected a statement"),
            ("explain explain select 1", "not EXPLAIN again"),
            ("explain select 1 2", "1:18: expected FROM, found number 2"),
            ("index i", "expected a statement (SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, REINDEX, ANALYZE, EXPLAIN, BEGIN, COMMIT, ROLLBACK, GRANT, REVOKE, SHOW)"),
            ("analyze select", "SELECT is a reserved word"),
            ("analyze t u", "1:11"),
            ("explain analyze t", "expected SELECT after EXPLAIN ANALYZE"),
            ("explain analyze delete from t", "expected SELECT after EXPLAIN ANALYZE"),
        ] {
            let err = parse(sql).unwrap_err().to_string();
            assert!(err.contains(expected), "{sql}: {err}");
        }
    }

    /// Random expression trees: printing then parsing must give the same tree.
    #[test]
    fn random_expressions_round_trip() {
        let mut seed: u64 = 0x5eed_1234_abcd_0001;
        let mut next = move || {
            // xorshift64
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        fn gen(next: &mut impl FnMut() -> u64, depth: u32) -> Expr {
            let pick = next() % if depth == 0 { 5 } else { 10 };
            match pick {
                0 => Expr::Literal(Literal::Integer((next() % 2001) as i64 - 1000)),
                1 => Expr::Literal(Literal::Text(
                    ["", "x", "it's"][(next() % 3) as usize].into(),
                )),
                2 => Expr::Literal(match next() % 3 {
                    0 => Literal::Boolean(true),
                    1 => Literal::Boolean(false),
                    _ => Literal::Null,
                }),
                3 | 4 => Expr::Column(["a", "b", "c"][(next() % 3) as usize].into()),
                5 => Expr::Unary {
                    op: if next().is_multiple_of(2) {
                        UnaryOp::Not
                    } else {
                        UnaryOp::Neg
                    },
                    expr: Box::new(gen(next, depth - 1)),
                },
                6 => Expr::IsNull {
                    expr: Box::new(gen(next, depth - 1)),
                    negated: next().is_multiple_of(2),
                },
                _ => {
                    const OPS: [BinaryOp; 12] = [
                        BinaryOp::Or,
                        BinaryOp::And,
                        BinaryOp::Eq,
                        BinaryOp::NotEq,
                        BinaryOp::Lt,
                        BinaryOp::LtEq,
                        BinaryOp::Gt,
                        BinaryOp::GtEq,
                        BinaryOp::Add,
                        BinaryOp::Sub,
                        BinaryOp::Mul,
                        BinaryOp::Div,
                    ];
                    binary(
                        OPS[(next() % 12) as usize],
                        gen(next, depth - 1),
                        gen(next, depth - 1),
                    )
                }
            }
        }
        for _ in 0..3000 {
            let e = gen(&mut next, 5);
            let printed = e.to_string();
            let back = parse_expression(&printed).unwrap_or_else(|err| panic!("{printed}: {err}"));
            assert_eq!(back, e, "{printed}");
        }
    }

    #[test]
    fn user_statements() {
        for sql in [
            "DROP USER ann",
            "GRANT ALL ON t TO ann",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO ann",
            "REVOKE SELECT ON t FROM ann",
            "SHOW USERS",
            "SHOW GRANTS",
        ] {
            assert_eq!(parse(sql).unwrap()[0].to_string(), sql);
        }
        let statements = parse(
            "create user ann password 'it''s me'; CREATE USER b PASSWORD 'x' ADMIN; \
             ALTER USER ann PASSWORD ''",
        )
        .unwrap();
        let password = |text: &str| Password(text.into());
        assert_eq!(
            statements,
            [
                Statement::CreateUser {
                    name: "ann".into(),
                    password: password("it's me"),
                    admin: false,
                },
                Statement::CreateUser {
                    name: "b".into(),
                    password: password("x"),
                    admin: true,
                },
                Statement::SetPassword {
                    name: "ann".into(),
                    password: password(""),
                },
            ]
        );
        // Neither way of printing shows the password.
        assert_eq!(
            statements[0].to_string(),
            "CREATE USER ann PASSWORD '********'"
        );
        assert!(!format!("{statements:?}").contains("it's me"));
        // The words are still free for names.
        for word in [
            "user", "users", "password", "admin", "grant", "revoke", "show", "grants", "alter",
            "to", "all", "backup", "status", "sessions", "stop", "session",
        ] {
            let sql = format!("SELECT {word} FROM {word}");
            assert_eq!(parse(&sql).unwrap()[0].to_string(), sql);
        }
        for (sql, why) in [
            ("CREATE USER ann", "expected PASSWORD"),
            ("CREATE USER ann PASSWORD secret", "a password in quotes"),
            ("ALTER TABLE t", "expected USER"),
            ("GRANT ON t TO ann", "SELECT, INSERT, UPDATE, DELETE or ALL"),
            ("GRANT ALL, SELECT ON t TO ann", "expected ON"),
            ("GRANT ALL ON t FROM ann", "expected TO"),
            ("REVOKE ALL ON t TO ann", "expected FROM"),
            ("SHOW THINGS", "USERS, GRANTS, STATUS or SESSIONS"),
            ("BACKUP TO shop", "a name in quotes"),
            ("BACKUP 'shop'", "end of input"),
            ("STOP 3", "expected SESSION"),
            ("STOP SESSION -3", "the number of a session"),
        ] {
            assert!(error(sql).contains(why), "{sql}: {}", error(sql));
        }
    }

    #[test]
    fn administration_statements() {
        for sql in [
            "BACKUP",
            "BACKUP TO 'it''s'",
            "SHOW STATUS",
            "SHOW SESSIONS",
            "STOP SESSION 12",
            "PROMOTE",
        ] {
            assert_eq!(parse(sql).unwrap()[0].to_string(), sql);
        }
    }
}
