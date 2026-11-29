<?
FetchResult data = fetch("https://countriesnow.space/api/v0.1/countries/population/cities")

JsonValue a = jsonDecode(data.body)

println(jsonEncode(a))
