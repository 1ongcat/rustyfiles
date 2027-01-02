import Foundation
import Security

/// Lightweight wrapper around macOS Keychain (`Security.framework`) for storing
/// optional archive passwords and network server credentials without touching UserDefaults.
enum KeychainStore {
    static let archiveService = "com.rustyfiles.archive"

    // MARK: - Generic passwords (e.g. encrypted archives)

    @discardableResult
    static func setGenericPassword(_ password: String, service: String, account: String) -> Bool {
        guard let data = password.data(using: .utf8) else { return false }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let attrs: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]
        let status = SecItemUpdate(query as CFDictionary, attrs as CFDictionary)
        if status == errSecSuccess {
            return true
        }
        guard status == errSecItemNotFound else { return false }
        var item = query
        for (k, v) in attrs { item[k] = v }
        return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
    }

    static func genericPassword(service: String, account: String) -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data
        else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func deleteGenericPassword(service: String, account: String) {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
    }

    // MARK: - Internet passwords (SMB / AFP / FTP / WebDAV)

    private static func protocolAttr(for url: URL) -> CFString? {
        switch url.scheme?.lowercased() {
        case "smb": kSecAttrProtocolSMB
        case "afp": kSecAttrProtocolAFP
        case "ftp": kSecAttrProtocolFTP
        case "http": kSecAttrProtocolHTTP
        case "https": kSecAttrProtocolHTTPS
        default: nil
        }
    }

    private static func internetQuery(for url: URL) -> [String: Any]? {
        guard let host = url.host, !host.isEmpty,
              let proto = protocolAttr(for: url)
        else { return nil }
        var query: [String: Any] = [
            kSecClass as String: kSecClassInternetPassword,
            kSecAttrServer as String: host,
            kSecAttrProtocol as String: proto,
        ]
        if let port = url.port {
            query[kSecAttrPort as String] = port
        }
        return query
    }

    @discardableResult
    static func setInternetPassword(_ password: String, account: String, for url: URL) -> Bool {
        guard var query = internetQuery(for: url),
              let data = password.data(using: .utf8)
        else { return false }
        query[kSecAttrAccount as String] = account
        let attrs: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]
        let status = SecItemUpdate(query as CFDictionary, attrs as CFDictionary)
        if status == errSecSuccess {
            return true
        }
        guard status == errSecItemNotFound else { return false }
        var item = query
        for (k, v) in attrs { item[k] = v }
        return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
    }

    static func internetPassword(for url: URL) -> (account: String, password: String)? {
        guard var query = internetQuery(for: url) else { return nil }
        if let user = url.user, !user.isEmpty {
            query[kSecAttrAccount as String] = user
        }
        query[kSecReturnAttributes as String] = true
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let dict = result as? [String: Any],
              let account = dict[kSecAttrAccount as String] as? String,
              let data = dict[kSecValueData as String] as? Data,
              let password = String(data: data, encoding: .utf8)
        else { return nil }
        return (account, password)
    }

    static func deleteInternetPassword(for url: URL) {
        guard var query = internetQuery(for: url) else { return }
        if let user = url.user, !user.isEmpty {
            query[kSecAttrAccount as String] = user
        }
        SecItemDelete(query as CFDictionary)
    }
}
