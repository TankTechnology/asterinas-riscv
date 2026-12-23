// SPDX-License-Identifier: MPL-2.0
// Expose the sole item in a disposable PCManFM view to the X11 test.
#include <fm-standard-view.h>
#include <string.h>
#include <unistd.h>

static gboolean inspect_view(gpointer data)
{
    const char *directory = data;
    GList *windows = gtk_window_list_toplevels();
    gboolean keep = G_SOURCE_CONTINUE;
    for (GList *node = windows; node; node = node->next) {
        GtkWindow *win = GTK_WINDOW(node->data);
        if (!gtk_window_is_active(win))
            continue;
        GtkWidget *focus = gtk_window_get_focus(win);
        if (!focus)
            continue;
        GtkWidget *view = gtk_widget_get_ancestor(focus, FM_STANDARD_VIEW_TYPE);
        if (!view || !gtk_widget_get_mapped(view))
            continue;
        FmFolderView *folder = FM_FOLDER_VIEW(view);
        FmPath *cwd = fm_folder_view_get_cwd(folder);
        if (!cwd)
            continue;
        gchar *path = fm_path_to_str(cwd);
        gboolean matches = !g_strcmp0(path, directory);
        g_free(path);
        if (!matches)
            continue;
        GtkTreeModel *model = GTK_TREE_MODEL(fm_folder_view_get_model(folder));
        GtkTreeIter iter;
        if (!model || gtk_tree_model_iter_n_children(model, NULL) != 1 ||
            !gtk_tree_model_get_iter_first(model, &iter))
            continue;
        FmFileInfo *file = NULL;
        gtk_tree_model_get(model, &iter, FM_FOLDER_MODEL_COL_INFO, &file, -1);
        if (!file)
            continue;
        gchar *item = fm_path_to_str(fm_file_info_get_path(file));
        gdk_property_change(gtk_widget_get_window(GTK_WIDGET(win)),
                            gdk_atom_intern_static_string("_MEGREZ_FOLDER_ITEM"),
                            gdk_atom_intern_static_string("UTF8_STRING"), 8,
                            GDK_PROP_MODE_REPLACE, (const guchar *)item, strlen(item));
        g_free(item);
        keep = G_SOURCE_REMOVE;
        break;
    }
    g_list_free(windows);
    return keep;
}

G_MODULE_EXPORT void gtk_module_init(gint *argc, gchar ***argv)
{
    const char *directory = g_getenv("MEGREZ_TEST_FOLDER");
    if (getuid() == 1000 && directory && g_str_has_prefix(directory, "/tmp/mg-gio-"))
        g_timeout_add_full(G_PRIORITY_DEFAULT, 100, inspect_view, g_strdup(directory), g_free);
}
