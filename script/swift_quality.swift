// Use the parser shipped with Xcode. Comments and strings are not executable expressions.
import Foundation
import SwiftParser
import SwiftSyntax

func forcedOperations(_ source: String, path: String) -> [String] {
    let tree = Parser.parse(source: source)
    var findings: [String] = []
    for token in tree.tokens(viewMode: .sourceAccurate) where token.text == "!" {
        guard let node = token.parent,
              node.is(ForceUnwrapExprSyntax.self) || node.is(TryExprSyntax.self)
                || node.is(AsExprSyntax.self) || node.is(UnresolvedAsExprSyntax.self)
        else { continue }
        var scopes: [String] = []
        var parent = node.parent
        while let scope = parent {
            if let function = scope.as(FunctionDeclSyntax.self) {
                scopes.append(function.name.text + function.signature.trimmedDescription)
            } else if let type = scope.as(StructDeclSyntax.self) {
                scopes.append(type.name.text)
            } else if let type = scope.as(EnumDeclSyntax.self) {
                scopes.append(type.name.text)
            } else if let binding = scope.as(PatternBindingSyntax.self) {
                scopes.append(binding.pattern.trimmedDescription)
            } else if let argument = scope.as(LabeledExprSyntax.self), let label = argument.label {
                scopes.append(label.text)
            }
            parent = scope.parent
        }
        findings.append(([path] + scopes.reversed() + [node.trimmedDescription]).joined(separator: " | "))
    }
    return findings
}

// Remove the matching entry with each cleanup. Duplicates consume separate allowances.
let legacy = [
    #"Sources/Models/AppIdentity.swift | AppIdentity | googleCalendarBaseURL | URL(string: "https://www.googleapis.com/calendar/v3")!"#,
    #"Sources/Models/AppIdentity.swift | AppIdentity | googleOAuthAuthorizeURL | URL(string: "https://accounts.google.com/o/oauth2/v2/auth")!"#,
    #"Sources/Models/AppIdentity.swift | AppIdentity | googleOAuthTokenURL | URL(string: "https://oauth2.googleapis.com/token")!"#,
    "Sources/Services/GoogleOAuth/GoogleOAuthClient.swift | GoogleOAuthClient | authorizationURL(redirectURI: String, pkce: GoogleOAuthPKCE) throws -> URL | components | URLComponents(url: AppIdentity.googleOAuthAuthorizeURL, resolvingAgainstBaseURL: false)!",
]

func violations(_ actual: [String], allowed: [String]) -> [String] {
    var remaining = allowed
    var errors: [String] = []
    for item in actual {
        if let index = remaining.firstIndex(of: item) {
            remaining.remove(at: index)
        } else {
            errors.append("New forced operation: \(item)")
        }
    }
    return errors + remaining.map { "Remove stale allowance: \($0)" }
}

let fixture = "func f() { _ = x! }"
let original = forcedOperations(fixture, path: "fixture")
precondition(original.count == 1)
for replacement in ["y!", "try! fetch()", "x as! Int", "x!; _ = x!"] {
    let changed = forcedOperations(fixture.replacingOccurrences(of: "x!", with: replacement), path: "fixture")
    precondition(!changed.isEmpty && !violations(changed, allowed: original).isEmpty)
}
precondition(!violations([], allowed: original).isEmpty)
precondition(violations(forcedOperations("let x = \"try!\" // y!", path: "fixture"), allowed: []).isEmpty)

let files = try FileManager.default.subpathsOfDirectory(atPath: "Sources").filter { $0.hasSuffix(".swift") }
precondition(!files.isEmpty)
let actual = try files.sorted().flatMap { file in
    let path = "Sources/" + file
    return forcedOperations(try String(contentsOfFile: path, encoding: .utf8), path: path)
}
let errors = violations(actual, allowed: legacy)
for error in errors { print(error) }
exit(errors.isEmpty ? 0 : 1)
