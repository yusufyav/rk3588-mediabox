/* YuTube gezinme bekçisi (WebKitGTK 6.0 web süreci uzantısı).
 * Ana çerçevenin sarıcı kökenden (ör. https://dev.yutube.desktop/) başka bir belgeye gitmesini,
 * istek ağa çıkmadan iptal eder. send-request çerçeve kimliği vermez; ayrım şu ölçülebilir kurala
 * dayanır: ana çerçeve gezinmesi başladığında WebKitWebPage:uri hedef adrese geçer, o belgenin ana
 * isteğinin adresi de ona eşittir. Alt çerçeve ve alt kaynak isteklerinin adresi sayfa adresine eşit
 * olmaz (sayfa adresi sarıcı köken olarak kalır). Engel listesi yok; başka hiçbir isteğe dokunulmaz. */
#include <webkit/webkit-web-process-extension.h>
#include <string.h>

static gchar *origin_prefix;
static gboolean debug;

static gchar *host_of(const char *uri) {
    GUri *u = uri ? g_uri_parse(uri, G_URI_FLAGS_NONE, NULL) : NULL;
    gchar *h = g_strdup(u && g_uri_get_host(u) ? g_uri_get_host(u) : "-");
    if (u) g_uri_unref(u);
    return h;
}

static gboolean on_send_request(WebKitWebPage *page, WebKitURIRequest *req, WebKitURIResponse *redirect, gpointer data) {
    const char *ru = webkit_uri_request_get_uri(req);
    const char *pu = webkit_web_page_get_uri(page);
    gboolean main_doc = ru && pu && strcmp(ru, pu) == 0;
    gboolean outside = ru && !g_str_has_prefix(ru, origin_prefix);
    if (main_doc && outside) {
        if (debug) {
            gchar *h = host_of(ru);
            g_printerr("[yutube-navguard] {\"event\":\"navguard-cancel\",\"host\":\"%s\",\"redirect\":%s}\n", h, redirect ? "true" : "false");
            g_free(h);
        }
        /* İptal (TRUE) ana çerçeveyi about:blank'e düşürüp sarıcı sayfayı yok ediyordu (0.5 ölçümü).
         * Bunun yerine istek ağa çıkmayan bir data: adresine çevrilir; uygulamanın yanıt kararı
         * (köken dışı ana belge → reddet) bu belgeyi yüklemez ve mevcut sayfa yerinde kalır. */
        webkit_uri_request_set_uri(req, "data:text/plain,yutube-navguard");
        return FALSE;
    }
    return FALSE;
}

static void on_page_created(WebKitWebProcessExtension *ext, WebKitWebPage *page, gpointer data) {
    g_signal_connect(page, "send-request", G_CALLBACK(on_send_request), NULL);
    if (debug) g_printerr("[yutube-navguard] {\"event\":\"navguard-page\"}\n");
}

G_MODULE_EXPORT void webkit_web_process_extension_initialize_with_user_data(WebKitWebProcessExtension *ext, GVariant *data) {
    const char *origin = "https://dev.yutube.desktop/";
    if (data && g_variant_is_of_type(data, G_VARIANT_TYPE("(sb)"))) {
        g_variant_get(data, "(&sb)", &origin, &debug);
    }
    origin_prefix = g_strdup(origin);
    g_signal_connect(ext, "page-created", G_CALLBACK(on_page_created), NULL);
}
