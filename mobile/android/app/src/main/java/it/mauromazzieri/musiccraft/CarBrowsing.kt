package it.mauromazzieri.musiccraft

import android.content.Context
import android.os.Bundle
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.session.LibraryResult
import androidx.media3.session.MediaConstants
import androidx.media3.session.MediaLibraryService.LibraryParams
import androidx.media3.session.MediaLibraryService.MediaLibrarySession
import androidx.media3.session.MediaSession
import com.google.common.collect.ImmutableList
import com.google.common.util.concurrent.ListenableFuture
import com.google.common.util.concurrent.SettableFuture
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject

/**
 * The library as a car's screen browses it: four tabs (playlists, albums, artists, songs), each a
 * list the library answers in pages (`car_children`, docs/mobile.md), and voice or typed search.
 * Only songs on this phone are listed. Choosing a song plays its list from that song.
 */
class CarBrowsing(private val context: Context) : MediaLibrarySession.Callback {
    private val tabs = listOf(
        "playlists" to R.string.playlists,
        "albums" to R.string.albums,
        "artists" to R.string.artists,
        "songs" to R.string.songs,
    )
    /** How many tabs the car's screen has room for, as it said when it opened the library. */
    @Volatile private var tabLimit = tabs.size

    override fun onGetLibraryRoot(
        session: MediaLibrarySession,
        browser: MediaSession.ControllerInfo,
        params: LibraryParams?,
    ): ListenableFuture<LibraryResult<MediaItem>> {
        tabLimit = params?.extras?.getInt(MediaConstants.EXTRAS_KEY_ROOT_CHILDREN_LIMIT, tabs.size) ?: tabs.size
        val extras = Bundle().apply { putBoolean(SEARCH_SUPPORTED, true) }
        val root = list(ROOT, context.getString(R.string.app_name))
        return SettableFuture.create<LibraryResult<MediaItem>>().apply {
            set(LibraryResult.ofItem(root, LibraryParams.Builder().setExtras(extras).build()))
        }
    }

    override fun onGetChildren(
        session: MediaLibrarySession,
        browser: MediaSession.ControllerInfo,
        parentId: String,
        page: Int,
        pageSize: Int,
        params: LibraryParams?,
    ): ListenableFuture<LibraryResult<ImmutableList<MediaItem>>> = later {
        if (parentId == ROOT) {
            val items = tabs.take(tabLimit.coerceAtLeast(1)).map { (id, name) -> list(id, context.getString(name)) }
            return@later LibraryResult.ofItemList(pageOf(items, page, pageSize), params)
        }
        val answer = MusicLibrary.whenRead {
            runCatching {
                Core.ask("car_children") {
                    put("parent", parentId)
                    put("page", page.coerceAtLeast(0))
                    put("page_size", pageSize.coerceAtLeast(1))
                } as JSONObject
            }.getOrNull()
        }
        when {
            answer == null && !MusicLibrary.state.value.hasFolder ->
                LibraryResult.ofItemList(listOf(note(context.getString(R.string.car_no_folder))), params)
            answer == null -> LibraryResult.ofError(LibraryResult.RESULT_ERROR_BAD_VALUE)
            else -> LibraryResult.ofItemList(nodes(answer.getJSONArray("nodes")), params)
        }
    }

    override fun onGetItem(
        session: MediaLibrarySession,
        browser: MediaSession.ControllerInfo,
        mediaId: String,
    ): ListenableFuture<LibraryResult<MediaItem>> = later {
        val song = MusicLibrary.state.value.songs[songIdOf(mediaId)]
        when {
            song != null -> LibraryResult.ofItem(row(mediaId, song.title, song.artist, true), null)
            '|' !in mediaId -> LibraryResult.ofItem(list(mediaId, ""), null)
            else -> LibraryResult.ofError(LibraryResult.RESULT_ERROR_BAD_VALUE)
        }
    }

    override fun onSearch(
        session: MediaLibrarySession,
        browser: MediaSession.ControllerInfo,
        query: String,
        params: LibraryParams?,
    ): ListenableFuture<LibraryResult<Void>> = later {
        val found = search(query)
        session.notifySearchResultChanged(browser, query, found.size, params)
        LibraryResult.ofVoid()
    }

    override fun onGetSearchResult(
        session: MediaLibrarySession,
        browser: MediaSession.ControllerInfo,
        query: String,
        page: Int,
        pageSize: Int,
        params: LibraryParams?,
    ): ListenableFuture<LibraryResult<ImmutableList<MediaItem>>> = later {
        LibraryResult.ofItemList(pageOf(search(query), page, pageSize), params)
    }

    /**
     * A row chosen in the car (or asked for by voice) comes with its id alone: it becomes the songs
     * of its list. Songs the phone's own screens send already have their file, and play as they are.
     */
    override fun onSetMediaItems(
        mediaSession: MediaSession,
        controller: MediaSession.ControllerInfo,
        mediaItems: MutableList<MediaItem>,
        startIndex: Int,
        startPositionMs: Long,
    ): ListenableFuture<MediaSession.MediaItemsWithStartPosition> {
        if (mediaItems.all { it.localConfiguration != null }) {
            return SettableFuture.create<MediaSession.MediaItemsWithStartPosition>().apply {
                set(MediaSession.MediaItemsWithStartPosition(mediaItems, startIndex, startPositionMs))
            }
        }
        val chosen = mediaItems.singleOrNull()
        if (chosen == null) {
            return later {
                MediaSession.MediaItemsWithStartPosition(resolve(mediaItems), startIndex, startPositionMs)
            }
        }
        return later {
            val spoken = chosen.requestMetadata.searchQuery
            val played = MusicLibrary.whenRead {
                val queue = runCatching {
                    Core.ask("car_queue") {
                        if (chosen.mediaId.isEmpty() && spoken != null) put("list", "search/${spoken.trim()}")
                        else put("id", chosen.mediaId)
                    } as JSONObject
                }.getOrNull() ?: return@whenRead null
                val ids = queue.optJSONArray("songs")?.let { a -> (0 until a.length()).map { a.optString(it) } } ?: emptyList()
                val start = queue.optInt("start")
                val (items, first) = MusicLibrary.mediaItems(ids, start)
                // The chosen song must be the one that starts, or nothing changes.
                if (items.getOrNull(first)?.mediaId != ids.getOrNull(start)) null else items to first
            }
            // Nothing that plays: the car is told it failed, and the player stays as it was.
            checkNotNull(played) { "nothing to play" }
            MediaSession.MediaItemsWithStartPosition(played.first, played.second, 0)
        }
    }

    override fun onAddMediaItems(
        mediaSession: MediaSession,
        controller: MediaSession.ControllerInfo,
        mediaItems: MutableList<MediaItem>,
    ): ListenableFuture<MutableList<MediaItem>> = later { resolve(mediaItems).toMutableList() }

    /** Each item as the player needs it, with its file; fails if one of them is not on the phone. */
    private suspend fun resolve(items: List<MediaItem>): List<MediaItem> {
        val out = MusicLibrary.whenRead {
            items.map { item ->
                if (item.localConfiguration != null) item
                else MusicLibrary.mediaItems(listOf(songIdOf(item.mediaId)), 0).first.singleOrNull()
                    ?: return@whenRead null
            }
        }
        return checkNotNull(out) { "a song is not on this phone" }
    }

    private suspend fun search(query: String): List<MediaItem> {
        val found = MusicLibrary.whenRead { runCatching { Core.ask("car_search") { put("text", query) } as JSONArray }.getOrNull() }
        return found?.let(::nodes) ?: emptyList()
    }

    private fun nodes(a: JSONArray): List<MediaItem> = (0 until a.length()).map { i ->
        val n = a.getJSONObject(i)
        val id = n.getString("id")
        val playable = n.optBoolean("playable")
        val title = n.optString("title").ifEmpty {
            context.getString(if (id.startsWith("artist/")) R.string.unknown_artist else R.string.unknown_album)
        }
        if (playable) row(id, title, n.optString("subtitle"), true) else list(id, title, n.optString("subtitle"))
    }

    /** The song of a row id (`<list>|<place>:<song>`), or the id itself for a bare song id. */
    private fun songIdOf(id: String): String = id.substringAfterLast('|').substringAfter(':')

    /** One page of `items`, computed without overflow for any page and size a car may ask. */
    private fun <T> pageOf(items: List<T>, page: Int, pageSize: Int): List<T> {
        val size = pageSize.coerceAtLeast(1).toLong()
        val from = page.coerceAtLeast(0).toLong() * size
        if (from >= items.size) return emptyList()
        return items.drop(from.toInt()).take(size.coerceAtMost(Int.MAX_VALUE.toLong()).toInt())
    }

    private fun list(id: String, title: String, subtitle: String = ""): MediaItem = row(id, title, subtitle, false)

    /** A line that only says something, neither a list nor a song. */
    private fun note(text: String): MediaItem = MediaItem.Builder()
        .setMediaId(NOTE)
        .setMediaMetadata(MediaMetadata.Builder().setTitle(text).setIsBrowsable(false).setIsPlayable(false).build())
        .build()

    private fun row(id: String, title: String, subtitle: String, playable: Boolean): MediaItem {
        val type = when {
            playable -> MediaMetadata.MEDIA_TYPE_MUSIC
            id.startsWith("album/") -> MediaMetadata.MEDIA_TYPE_ALBUM
            id.startsWith("artist/") -> MediaMetadata.MEDIA_TYPE_ARTIST
            id.startsWith("playlist/") -> MediaMetadata.MEDIA_TYPE_PLAYLIST
            else -> MediaMetadata.MEDIA_TYPE_FOLDER_MIXED
        }
        val meta = MediaMetadata.Builder()
            .setTitle(title)
            .setIsBrowsable(!playable)
            .setIsPlayable(playable)
            .setMediaType(type)
        if (subtitle.isNotEmpty()) meta.setArtist(subtitle).setSubtitle(subtitle)
        return MediaItem.Builder().setMediaId(id).setMediaMetadata(meta.build()).build()
    }

    /** Answers on the library's own thread, so that the car's requests never wait on the main one. */
    private fun <T> later(work: suspend () -> T): ListenableFuture<T> {
        val future = SettableFuture.create<T>()
        MusicLibrary.scope.launch { runCatching { work() }.onSuccess { future.set(it) }.onFailure { future.setException(it) } }
        return future
    }

    private companion object {
        const val ROOT = "root"
        const val NOTE = "note"
        /** Tells a car that the library answers searches (the browser service's own key). */
        const val SEARCH_SUPPORTED = "android.media.browse.SEARCH_SUPPORTED"
    }
}
